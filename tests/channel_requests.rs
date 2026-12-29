//! The requests that set a channel up (RFC 4254 §6): what they ask for, and
//! that a refused `sftp` subsystem or terminal is reported at once. Runs
//! against an in-process russh server; needs no sshd.

mod common;

use std::sync::Arc;
use std::time::Duration;

use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
use russh::{Channel, ChannelId, Pty};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;

use wayterm::transport::connection::SshConnection;
use wayterm::transport::ssh::SSHTransport;
use wayterm::transport::supervisor::{ConnectParams, ConnectionSupervisor};
use wayterm::transport::types::{Transport, TransportEvent};

/// Far more than any answer in here takes.
const LIMIT: Duration = Duration::from_secs(5);

/// What the server says to a subsystem or terminal request.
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
}

/// Accepts any password and session channel and runs a "shell" that prints a
/// prompt.
struct Server {
    answer: Answer,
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
        session.data(channel, b"$ ".as_slice())
    }
}

/// A connection to a server giving `answer`, and what it sees.
async fn connect(answer: Answer) -> (Arc<SshConnection>, mpsc::UnboundedReceiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = server::Config::default();
    config.keys.push(common::host_key());
    let config = Arc::new(config);
    let (seen, sightings) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let config = Arc::clone(&config);
            let handler = Server {
                answer,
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
    let params = ConnectParams {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "user".into(),
    };
    let conn = ConnectionSupervisor::new()
        .get_or_connect(&params, &common::password_auth("any"))
        .await
        .expect("connect to the in-process server");
    (conn, sightings)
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

/// A terminal tab on a server giving `answer`: its output up to the shell's
/// prompt.
async fn terminal_output(answer: Answer) -> String {
    let (conn, _seen) = connect(answer).await;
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
    let output = terminal_output(Answer::Refuse).await;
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
        assert_eq!(terminal_output(answer).await, "motd\r\n$ ");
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
