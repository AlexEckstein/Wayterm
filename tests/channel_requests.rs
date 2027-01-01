//! The requests that set a channel up (RFC 4254 §6): what they ask for, and
//! that a refused `sftp` subsystem, terminal or shell is reported. Also that a
//! link which dies while one is sending is given up on. Runs against an
//! in-process russh server; needs no sshd.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
use russh::{Channel, ChannelId, Pty};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use wayterm::sftp::shell_cwd::ShellCwdProbe;
use wayterm::transport::connection::SshConnection;
use wayterm::transport::ssh::SSHTransport;
use wayterm::transport::supervisor::{ConnectParams, ConnectionSupervisor, HopAuth, Keepalive};
use wayterm::transport::types::{Transport, TransportEvent, TransportState};

/// Far more than any answer in here takes.
const LIMIT: Duration = Duration::from_secs(5);

/// What the server says to a subsystem, terminal, shell or command request.
#[derive(Clone, Copy)]
enum Answer {
    Grant,
    Refuse,
    Silence,
}

/// What the server saw the client do.
#[derive(Debug)]
enum Seen {
    /// A channel was closed.
    Closed,
    /// The terminal modes of a PTY request.
    Modes(Vec<(Pty, u32)>),
    Subsystem,
    /// An `exec` request, answered or not as `shell` says.
    Exec,
}

/// Accepts any password and session channel and runs a "shell" that prints a
/// prompt.
struct Server {
    /// To a subsystem or terminal request.
    answer: Answer,
    /// To a shell or command request.
    shell: Answer,
    channels: Vec<Channel<Msg>>,
    seen: mpsc::UnboundedSender<Seen>,
}

impl Server {
    fn reply(&self, channel: ChannelId, session: &mut Session) -> Result<(), russh::Error> {
        match self.answer {
            Answer::Grant => session.channel_success(channel),
            Answer::Refuse => session.channel_failure(channel),
            Answer::Silence => Ok(()),
        }
    }

    /// The shell, or the command in its place: a prompt unless refused.
    fn run(&self, channel: ChannelId, session: &mut Session) -> Result<(), russh::Error> {
        match self.shell {
            Answer::Grant => session.channel_success(channel)?,
            Answer::Refuse => return session.channel_failure(channel),
            Answer::Silence => {}
        }
        session.data(channel, b"$ ".as_slice())
    }
}

impl server::Handler for Server {
    type Error = russh::Error;

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.push(channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_close(
        &mut self,
        _channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = self.seen.send(Seen::Closed);
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        _name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = self.seen.send(Seen::Subsystem);
        self.reply(channel, session)
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = self.seen.send(Seen::Modes(modes.to_vec()));
        // Output may be on its way before the answer.
        session.data(channel, b"motd\r\n".as_slice())?;
        self.reply(channel, session)
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.run(channel, session)
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        _command: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = self.seen.send(Seen::Exec);
        self.run(channel, session)
    }
}

/// A connection to a server giving `answer`, which grants shells and
/// commands, and what it sees.
async fn connect(answer: Answer) -> (Arc<SshConnection>, mpsc::UnboundedReceiver<Seen>) {
    connect_with(answer, Answer::Grant).await
}

/// The same, with `shell` for its answer to a shell or command.
async fn connect_with(
    answer: Answer,
    shell: Answer,
) -> (Arc<SshConnection>, mpsc::UnboundedReceiver<Seen>) {
    let (seen, sightings) = mpsc::unbounded_channel();
    let addr = serve(server::Config::default(), answer, shell, seen).await;
    (dial(addr, common::password_auth("any")).await, sightings)
}

/// Where a server with `config` and a host key of its own listens.
async fn serve(
    mut config: server::Config,
    answer: Answer,
    shell: Answer,
    seen: mpsc::UnboundedSender<Seen>,
) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    config.keys.push(common::host_key());
    let config = Arc::new(config);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let config = Arc::clone(&config);
            let handler = Server {
                answer,
                shell,
                channels: Vec::new(),
                seen: seen.clone(),
            };
            tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, stream, handler).await {
                    let _ = session.await;
                }
            });
        }
    });
    addr
}

/// An authenticated connection to the server at `addr`.
async fn dial(addr: SocketAddr, auth: HopAuth) -> Arc<SshConnection> {
    let params = ConnectParams {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "user".into(),
    };
    ConnectionSupervisor::new()
        .get_or_connect(&params, &auth)
        .await
        .expect("connect to the in-process server")
}

/// Forwards one connection to `server` until the client has sent `after`
/// bytes, then reads neither side again and keeps both open. To the client that
/// is a link gone silently dead: no answer, no reset and no end of stream. The
/// receiver hears when that happens.
async fn dying_link(server: SocketAddr, after: usize) -> (SocketAddr, oneshot::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (died, death) = oneshot::channel();
    tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        let mut server = TcpStream::connect(server).await.unwrap();
        let (mut from_client, mut to_client) = client.split();
        let (mut from_server, mut to_server) = server.split();
        let upstream = async {
            let mut buffer = [0; 16 * 1024];
            let mut forwarded = 0;
            while forwarded < after {
                let read = from_client.read(&mut buffer).await.unwrap();
                assert!(read > 0, "the client hung up");
                to_server.write_all(&buffer[..read]).await.unwrap();
                forwarded += read;
            }
        };
        tokio::select! {
            () = upstream => {}
            _ = tokio::io::copy(&mut from_server, &mut to_client) => {}
        }
        let _ = died.send(());
        // Both sockets stay open for as long as this task holds them.
        std::future::pending::<()>().await;
    });
    (addr, death)
}

/// russh sends its keepalives between writes only, so while one waits for room
/// in the socket a dead link goes unnoticed by them: the socket's own limit
/// has to end it (doc 04 §Keepalives).
#[tokio::test]
async fn a_link_that_dies_during_a_send_is_given_up_on() {
    // More than the kernel buffers on both sides, so that the send is still
    // writing when the link dies, and less than the channel's window, so that
    // it is the socket it waits for.
    const UPLOAD: usize = 32 << 20;
    let mut config = server::Config::default();
    config.window_size = 2 * UPLOAD as u32;
    let (seen, _sightings) = mpsc::unbounded_channel();
    let server = serve(config, Answer::Grant, Answer::Grant, seen).await;
    let (link, death) = dying_link(server, 1 << 20).await;
    let keepalive = Keepalive {
        interval: Some(Duration::from_secs(1)),
        max: 2,
    };
    let auth = HopAuth {
        keepalive,
        ..common::password_auth("any")
    };
    let conn = dial(link, auth).await;
    let (tx, mut rx) = mpsc::channel::<TransportEvent>(16);
    let mut transport = SSHTransport::new(Arc::clone(&conn), tx, 24, 80);
    timeout(LIMIT, transport.connect())
        .await
        .expect("the terminal waited for the answer")
        .expect("connected");
    // Handed back, so that the transport and its reader outlive the send.
    let sending = tokio::spawn(async move {
        let sent = transport.write(&vec![b'x'; UPLOAD]).await;
        (transport, sent)
    });
    timeout(LIMIT, death)
        .await
        .expect("the send never got under way")
        .expect("the link");

    // Three seconds of silence are all these keepalives allow.
    let lost = timeout(2 * LIMIT, async {
        loop {
            match rx.recv().await.expect("an event") {
                TransportEvent::ConnectionLost => break,
                TransportEvent::DataReceived(_) | TransportEvent::StateChanged(_) => {}
                ending => panic!("ended some other way: {ending:?}"),
            }
        }
    })
    .await;
    lost.expect("the dead link was never given up on");
    assert!(conn.is_closed());
    let (_transport, sent) = timeout(LIMIT, sending)
        .await
        .expect("the send is still waiting")
        .expect("its task");
    assert!(sent.is_err(), "the send claims to have gone through");
}

#[tokio::test]
async fn a_refused_sftp_subsystem_is_an_error() {
    let (conn, mut seen) = connect(Answer::Refuse).await;
    let opened = timeout(LIMIT, conn.open_sftp_channel())
        .await
        .expect("an answer");
    assert!(opened.is_err(), "handed out a channel the server refused");
    // Which does not stay open, counting against the server's MaxSessions.
    assert!(matches!(seen.recv().await, Some(Seen::Subsystem)));
    let closed = timeout(LIMIT, seen.recv()).await;
    assert!(
        matches!(closed, Ok(Some(Seen::Closed))),
        "the channel was left open"
    );
}

#[tokio::test]
async fn a_granted_sftp_subsystem_opens() {
    let (conn, _seen) = connect(Answer::Grant).await;
    timeout(LIMIT, conn.open_sftp_channel())
        .await
        .expect("an answer")
        .expect("the channel");
}

/// A server that owes an answer and gives none is left to the SFTP handshake,
/// which has its own limit.
#[tokio::test]
async fn an_unanswered_subsystem_request_is_not_waited_for_forever() {
    let (conn, mut seen) = connect(Answer::Silence).await;
    let opening = tokio::spawn(async move { conn.open_sftp_channel().await });
    assert!(matches!(seen.recv().await, Some(Seen::Subsystem)));
    // Nothing else is due now, so paused time runs straight to the limit.
    tokio::time::pause();
    let opened = opening.await.expect("its task");
    opened.expect("the channel");
}

/// A sidebar may go while that answer is still owed, and the channel is not to
/// stay behind on the server.
#[tokio::test]
async fn a_caller_that_gives_up_on_the_subsystem_leaves_no_channel_open() {
    let (conn, mut seen) = connect(Answer::Silence).await;
    let caller = Arc::clone(&conn);
    let opening = tokio::spawn(async move { caller.open_sftp_channel().await });
    let asked = timeout(LIMIT, seen.recv()).await;
    assert!(matches!(asked, Ok(Some(Seen::Subsystem))), "{asked:?}");
    opening.abort();
    // `conn` is still held, so nothing but the channel's own close is due.
    let closed = timeout(LIMIT, seen.recv()).await;
    assert!(
        matches!(closed, Ok(Some(Seen::Closed))),
        "the channel was left open: {closed:?}"
    );
    assert!(!conn.is_closed());
}

/// A probe whose `sh` never answers runs out of time and is dropped; the
/// channel its script ran on does not stay open on the server.
#[tokio::test]
async fn a_probe_that_runs_out_of_time_leaves_no_channel_open() {
    let (conn, mut seen) = connect_with(Answer::Grant, Answer::Silence).await;
    let probe = ShellCwdProbe::new(&conn, None);
    let running = tokio::spawn(async move { probe.run().await });
    // The server has taken the `exec` and will never end it.
    assert!(matches!(
        timeout(LIMIT, seen.recv()).await,
        Ok(Some(Seen::Exec))
    ));

    // Nothing else is due, so paused time runs straight to the probe's limit.
    tokio::time::pause();
    let answer = timeout(2 * LIMIT, running)
        .await
        .expect("the probe runs out of time");
    assert_eq!(answer.expect("the probe's task"), None);

    // `conn` is still held, so nothing but the channel's own close is due.
    let closed = timeout(LIMIT, seen.recv()).await;
    assert!(
        matches!(closed, Ok(Some(Seen::Closed))),
        "the channel was left open: {closed:?}"
    );
    assert!(!conn.is_closed());
}

/// A terminal tab on a server giving `answer` to the terminal request and
/// `shell` to the shell's: its output up to the shell's prompt.
async fn terminal_output(answer: Answer, shell: Answer) -> String {
    let (conn, _seen) = connect_with(answer, shell).await;
    let (tx, mut rx) = mpsc::channel::<TransportEvent>(16);
    let mut transport = SSHTransport::new(conn, tx, 24, 80);
    timeout(LIMIT, transport.connect())
        .await
        .expect("the terminal waited for the answer")
        .expect("connected");
    common::collect_echo(&mut rx, "$ ").await
}

/// The session goes on without a terminal, as OpenSSH's does, so that a
/// forced command behind a `no-pty` key still runs.
#[tokio::test]
async fn a_refused_terminal_is_reported_in_the_output() {
    let output = terminal_output(Answer::Refuse, Answer::Grant).await;
    assert!(
        output.starts_with("motd\r\n"),
        "output was lost: {output:?}"
    );
    assert!(
        output.contains("refused a terminal"),
        "nothing says why there is no prompt: {output:?}"
    );
}

#[tokio::test]
async fn a_granted_or_unanswered_terminal_adds_nothing_to_the_output() {
    for answer in [Answer::Grant, Answer::Silence] {
        assert_eq!(terminal_output(answer, answer).await, "motd\r\n$ ");
    }
}

/// Without its shell, or tmux, there is no session: the tab ends with the
/// reason, and not as a lost connection, which would be dialed again.
#[tokio::test]
async fn a_refused_shell_or_tmux_ends_the_terminal_with_the_reason() {
    for (pty, tmux, refused) in [
        (Answer::Grant, false, "a shell"),
        (Answer::Grant, true, "tmux"),
        (Answer::Refuse, false, "a shell"),
    ] {
        let (conn, _seen) = connect_with(pty, Answer::Refuse).await;
        let (tx, mut rx) = mpsc::channel::<TransportEvent>(16);
        let mut transport = SSHTransport::new(conn, tx, 24, 80);
        transport.set_tmux_enabled(tmux, "tab".into());
        timeout(LIMIT, transport.connect())
            .await
            .expect("the terminal waited for the answer")
            .expect("connected");

        let mut output = String::new();
        let reason = timeout(LIMIT, async {
            loop {
                match rx.recv().await.expect("an event") {
                    TransportEvent::DataReceived(bytes) => {
                        output.push_str(&String::from_utf8_lossy(&bytes));
                    }
                    TransportEvent::Error(reason) => break reason,
                    TransportEvent::StateChanged(_) => {}
                    ending => panic!("ended without a reason: {ending:?}"),
                }
            }
        })
        .await
        .expect("nothing says that the server refused");
        assert!(reason.contains(refused), "{reason}");
        // The first refusal is the terminal's, and only the first.
        assert_eq!(
            output.contains("refused a terminal"),
            matches!(pty, Answer::Refuse),
            "{output:?}"
        );
        assert_eq!(transport.state(), TransportState::Disconnected);

        transport.disconnect().await.expect("disconnected");
        drop(transport);
        while let Some(event) = rx.recv().await {
            assert!(
                matches!(event, TransportEvent::StateChanged(_)),
                "{event:?}"
            );
        }
    }
}

/// Without IUTF8 (RFC 8160) a Backspace at a canonical-mode prompt, `cat`'s
/// say, erases one byte of a character and leaves the rest.
#[tokio::test]
async fn the_terminal_is_asked_for_in_utf8_mode() {
    let (conn, mut seen) = connect(Answer::Grant).await;
    let (tx, _rx) = mpsc::channel::<TransportEvent>(16);
    let mut transport = SSHTransport::new(conn, tx, 24, 80);
    transport.connect().await.expect("connected");
    match timeout(LIMIT, seen.recv()).await {
        Ok(Some(Seen::Modes(modes))) => {
            assert!(modes.contains(&(Pty::IUTF8, 1)), "{modes:?}");
        }
        other => panic!("no terminal was asked for: {other:?}"),
    }
}
