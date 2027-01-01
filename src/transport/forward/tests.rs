use super::*;
use crate::store::model::HostKeyPolicy;
use crate::transport::connection::AppClientHandler;
use crate::transport::hostkey::{HostKeyDecision, HostKeyVerifier};
use russh::keys::PrivateKey;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::server::{self, Auth, ChannelOpenHandle, Session};
use russh::{Channel, ChannelId, ChannelMsg};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::AsFd;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpSocket;
use tokio::time::timeout;

const EVENT_WAIT: Duration = Duration::from_secs(5);
const IO_WAIT: Duration = Duration::from_secs(5);

fn local_rule(bind_port: u16, remote_host: &str, remote_port: u16, enabled: bool) -> ForwardRule {
    ForwardRule {
        kind: ForwardKind::Local,
        bind_addr: "127.0.0.1".to_string(),
        bind_port,
        remote_host: remote_host.to_string(),
        remote_port,
        enabled,
    }
}

fn engine_with(opener: ChannelOpener) -> (ForwardEngine, mpsc::Receiver<ForwardEvent>) {
    let (tx, rx) = mpsc::channel(64);
    (ForwardEngine::with_opener(opener, tx), rx)
}

/// An opener whose "remote" is an in-process echo task over a duplex
/// pair. When `fail_opens` is set, opens fail (refused remote) instead.
fn echo_opener(fail_opens: Arc<AtomicU32>) -> ChannelOpener {
    Arc::new(move |_host: String, _port: u16| {
        let fail_opens = Arc::clone(&fail_opens);
        Box::pin(async move {
            if fail_opens.load(Ordering::SeqCst) > 0 {
                return Err(TransportError::ChannelError("refused".to_string()));
            }
            let (mut client_end, mut server_end) = tokio::io::duplex(64 * 1024);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                loop {
                    match server_end.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if server_end.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            let pipe = move |mut local: TcpStream| {
                Box::pin(async move {
                    let _ = tokio::io::copy_bidirectional(&mut local, &mut client_end).await;
                }) as PipeFuture
            };
            Ok(Box::new(pipe) as Pipe)
        }) as OpenerFuture
    })
}

async fn next_event(rx: &mut mpsc::Receiver<ForwardEvent>) -> ForwardEvent {
    timeout(EVENT_WAIT, rx.recv())
        .await
        .expect("timed out waiting for a forward event")
        .expect("event channel closed")
}

/// A free loopback port (small reuse race, acceptable in tests). The socket
/// never listens: a parallel test's forked child may hold a copy past the
/// drop, which must neither accept nor keep the port from being bound.
async fn free_port() -> u16 {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    socket.local_addr().unwrap().port()
}

async fn write_and_echo(port: u16, payload: &[u8]) -> Vec<u8> {
    echo_at(SocketAddr::from(([127, 0, 0, 1], port)), payload).await
}

async fn echo_at(addr: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let mut sock = timeout(IO_WAIT, TcpStream::connect(addr))
        .await
        .expect("connect timed out")
        .expect("listener refused the connection");
    timeout(IO_WAIT, sock.write_all(payload))
        .await
        .expect("write timed out")
        .expect("write failed");
    let mut out = vec![0u8; payload.len()];
    timeout(IO_WAIT, sock.read_exact(&mut out))
        .await
        .expect("echo timed out")
        .expect("echo read failed");
    out
}

#[tokio::test]
async fn local_forward_copies_both_directions() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    engine.start(vec![local_rule(port, "remote.test", 80, true)]);
    assert_eq!(
        next_event(&mut rx).await,
        ForwardEvent {
            rule_id: 0,
            state: ForwardState::Listening,
        }
    );

    let payload = b"hello-forward";
    assert_eq!(write_and_echo(port, payload).await, payload);

    // The connection lived and died as counted transitions.
    assert_eq!(
        next_event(&mut rx).await,
        ForwardEvent {
            rule_id: 0,
            state: ForwardState::Active { conns: 1 },
        }
    );
    assert_eq!(
        next_event(&mut rx).await,
        ForwardEvent {
            rule_id: 0,
            state: ForwardState::Active { conns: 0 },
        }
    );
    engine.stop();
}

#[tokio::test]
async fn refused_remote_closes_one_conn_and_keeps_listening() {
    let fail_opens = Arc::new(AtomicU32::new(1));
    let (engine, mut rx) = engine_with(echo_opener(Arc::clone(&fail_opens)));
    let port = free_port().await;
    engine.start(vec![local_rule(port, "dead.test", 9, true)]);
    assert!(matches!(
        next_event(&mut rx).await.state,
        ForwardState::Listening
    ));

    // Refused remote: the server closes our socket cleanly (EOF).
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut buf = [0u8; 16];
    let n = timeout(IO_WAIT, sock.read(&mut buf))
        .await
        .expect("close timed out")
        .expect("read failed");
    assert_eq!(n, 0, "refused remote must EOF the accepted socket");
    let event = next_event(&mut rx).await;
    assert!(
        matches!(event.state, ForwardState::LastFailed { .. }),
        "failure must report LastFailed, got: {event:?}"
    );

    // The listener survived: flip the fake to serving and round-trip.
    fail_opens.store(0, Ordering::SeqCst);
    let payload = b"after-refusal";
    assert_eq!(write_and_echo(port, payload).await, payload);
    engine.stop();
}

#[tokio::test]
async fn stop_closes_the_listener() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    engine.start(vec![local_rule(port, "remote.test", 80, true)]);
    assert!(matches!(
        next_event(&mut rx).await.state,
        ForwardState::Listening
    ));

    engine.stop();
    assert_eq!(
        next_event(&mut rx).await,
        ForwardEvent {
            rule_id: 0,
            state: ForwardState::Stopped,
        }
    );
    // Second stop is idempotent: no new events, no panic.
    engine.stop();
    assert!(
        timeout(Duration::from_millis(200), rx.recv())
            .await
            .is_err(),
        "idempotent stop must not re-emit"
    );
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "stopped engine must not listen"
    );
}

#[tokio::test]
async fn set_enabled_toggles_a_rule_live() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    engine.start(vec![local_rule(port, "remote.test", 80, false)]);
    assert_eq!(
        next_event(&mut rx).await,
        ForwardEvent {
            rule_id: 0,
            state: ForwardState::Stopped,
        }
    );
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "disabled rule must not listen"
    );

    engine.set_enabled(0, true);
    assert!(matches!(
        next_event(&mut rx).await.state,
        ForwardState::Listening
    ));
    let payload = b"live-toggle";
    assert_eq!(write_and_echo(port, payload).await, payload);
    // Drain the Active transitions so later assertions see fresh events.
    assert!(matches!(
        next_event(&mut rx).await.state,
        ForwardState::Active { .. }
    ));
    assert!(matches!(
        next_event(&mut rx).await.state,
        ForwardState::Active { .. }
    ));

    engine.set_enabled(0, false);
    assert_eq!(
        next_event(&mut rx).await,
        ForwardEvent {
            rule_id: 0,
            state: ForwardState::Stopped,
        }
    );
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "disabling must close the listener"
    );

    // Unknown ids are ignored, never a panic.
    engine.set_enabled(99, true);
    engine.stop();
}

/// A Tunnels dialog can outlive the connection it was opened on, and still
/// flip a toggle: the stopped engine must not bind again.
#[tokio::test]
async fn a_stopped_engine_never_listens_again() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    engine.start(vec![local_rule(port, "remote.test", 80, true)]);
    assert_eq!(next_event(&mut rx).await.state, ForwardState::Listening);
    engine.stop();
    assert_eq!(next_event(&mut rx).await.state, ForwardState::Stopped);

    engine.set_enabled(0, false);
    engine.set_enabled(0, true);
    // A restarted listener would report itself once the runtime ran it.
    let event = timeout(Duration::from_millis(200), rx.recv()).await;
    assert!(
        event.is_err(),
        "a stopped engine took the toggle: {event:?}"
    );
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "a stopped engine listens again"
    );
}

/// A reconnect binds the same ports right after `stop`, so they must be
/// free by the time it returns. Nothing here awaits between the two: on
/// this current-thread runtime an aborted task has not run yet. The copy of
/// the socket stands in for one a forked child holds until it execs.
#[tokio::test]
async fn stopping_a_rule_frees_its_port_before_returning() {
    let stops: [fn(&ForwardEngine); 2] = [
        |engine| engine.stop(),
        |engine| engine.set_enabled(0, false),
    ];
    // A name may resolve to several addresses, and a stop frees all of them.
    for (stop, bind_addr) in stops
        .into_iter()
        .flat_map(|stop| [(stop, "127.0.0.1"), (stop, "localhost")])
    {
        let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
        let port = free_port().await;
        engine.start(vec![ForwardRule {
            bind_addr: bind_addr.to_string(),
            ..local_rule(port, "remote.test", 80, true)
        }]);
        assert_eq!(next_event(&mut rx).await.state, ForwardState::Listening);

        let bound: Vec<_> = match &*lock(&lock(&engine.inner.tasks)[&0].socket) {
            Socket::Open(listeners) => listeners
                .iter()
                .map(|listener| {
                    let copy = listener.as_fd().try_clone_to_owned().unwrap();
                    (listener.local_addr().unwrap(), copy)
                })
                .collect(),
            _ => panic!("a listening rule has an open socket"),
        };
        stop(&engine);
        for (addr, _copy) in &bound {
            assert!(std::net::TcpStream::connect(addr).is_err(), "{addr}");
            let rebound = std::net::TcpListener::bind(addr);
            assert!(rebound.is_ok(), "{addr}: {:?}", rebound.err());
        }
        assert_eq!(next_event(&mut rx).await.state, ForwardState::Stopped);
    }
}

/// A stop that beats the bind leaves nothing listening.
#[tokio::test]
async fn a_rule_stopped_before_its_bind_never_binds() {
    let addr = SocketAddr::from(([127, 0, 0, 1], free_port().await));
    let mut socket = Socket::Binding;
    socket.close();
    assert!(!socket.open(&[addr]).unwrap());
    assert!(matches!(socket, Socket::Closed));
}

/// A connection accepted just before a stop is aborted, not left running or
/// handed to the rule's next run.
#[tokio::test]
async fn a_connection_that_outlived_its_rule_is_aborted() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    engine.start(vec![local_rule(port, "remote.test", 80, true)]);
    assert_eq!(next_event(&mut rx).await.state, ForwardState::Listening);
    let old = Arc::clone(&lock(&engine.inner.tasks)[&0].socket);

    for enabled in [false, true] {
        engine.set_enabled(0, enabled);
        let conn = tokio::spawn(std::future::pending::<()>());
        let handle = conn.abort_handle();
        engine.inner.track(0, &old, conn);
        timeout(EVENT_WAIT, async {
            while !handle.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the connection was not aborted");
    }
    assert!(lock(&engine.inner.tasks)[&0].conns.is_empty());
    engine.stop();
}

#[tokio::test]
async fn remote_and_dynamic_kinds_are_skipped() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    let skipped = |kind| ForwardRule {
        kind,
        ..local_rule(port, "remote.test", 80, true)
    };
    engine.start(vec![
        skipped(ForwardKind::Remote),
        skipped(ForwardKind::Dynamic),
    ]);
    for id in 0..2 {
        assert_eq!(
            next_event(&mut rx).await,
            ForwardEvent {
                rule_id: id,
                state: ForwardState::Stopped,
            }
        );
    }
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "v2 kinds must bind nothing"
    );
    engine.stop();
}

#[tokio::test]
async fn bind_failure_reports_last_failed() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let squat = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = squat.local_addr().unwrap().port();
    engine.start(vec![local_rule(port, "remote.test", 80, true)]);
    let event = next_event(&mut rx).await;
    assert!(
        matches!(event.state, ForwardState::LastFailed { .. }),
        "taken port must report LastFailed, got: {event:?}"
    );
    engine.stop();
}

#[tokio::test]
async fn a_bind_failure_is_logged() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let squat = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = squat.local_addr().unwrap().port();
    // The runtime is current-thread: the listener task logs on this one.
    let (buffer, guard) = crate::logging::tests::capture(None);
    engine.start(vec![local_rule(port, "remote.test", 80, true)]);
    let event = next_event(&mut rx).await;
    drop(guard);
    assert!(
        matches!(event.state, ForwardState::LastFailed { .. }),
        "taken port must report LastFailed, got: {event:?}"
    );

    let output = buffer.contents();
    let line = output
        .lines()
        .find(|line| line.contains("forward failed to bind"))
        .unwrap_or_else(|| panic!("no bind failure line in:\n{output}"));
    assert!(line.contains("WARN"), "{line}");
    assert!(line.contains("rule=0"), "{line}");
    assert!(line.contains(&format!("bind_port={port}")), "{line}");
    assert!(!output.contains("forward listening"), "{output}");
    engine.stop();
}

/// Whether `localhost` is 127.0.0.1 and ::1 here, and both can be bound.
async fn localhost_is_dual_stack() -> bool {
    let resolved: Vec<SocketAddr> = lookup_host(("localhost", 0)).await.unwrap().collect();
    let dual = resolved.iter().any(SocketAddr::is_ipv4)
        && resolved.iter().any(SocketAddr::is_ipv6)
        && TcpListener::bind("[::1]:0").await.is_ok();
    if !dual {
        println!("Skipping: localhost is not both 127.0.0.1 and ::1 here");
    }
    dual
}

fn both_loopbacks(port: u16) -> [SocketAddr; 2] {
    [
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
    ]
}

fn localhost_rule(port: u16) -> ForwardRule {
    ForwardRule {
        bind_addr: "localhost".to_string(),
        ..local_rule(port, "remote.test", 80, true)
    }
}

/// A client told `localhost` may take either address, as with `ssh -L`.
#[tokio::test]
async fn a_name_is_served_on_every_address_it_resolves_to() {
    if !localhost_is_dual_stack().await {
        return;
    }
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    engine.start(vec![localhost_rule(port)]);
    assert_eq!(next_event(&mut rx).await.state, ForwardState::Listening);

    for addr in both_loopbacks(port) {
        assert_eq!(echo_at(addr, b"either-way").await, b"either-way", "{addr}");
    }
    engine.stop();
    for addr in both_loopbacks(port) {
        assert!(TcpStream::connect(addr).await.is_err(), "{addr}");
    }
}

/// One address taken by someone else does not fail the rule.
#[tokio::test]
async fn a_rule_listens_on_the_addresses_it_can_bind() {
    if !localhost_is_dual_stack().await {
        return;
    }
    for taken in 0..2 {
        let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
        let port = free_port().await;
        let _squat = TcpListener::bind(both_loopbacks(port)[taken])
            .await
            .unwrap();
        engine.start(vec![localhost_rule(port)]);
        assert_eq!(next_event(&mut rx).await.state, ForwardState::Listening);
        let free = both_loopbacks(port)[1 - taken];
        assert_eq!(echo_at(free, b"the-other").await, b"the-other");
        engine.stop();
    }
}

#[tokio::test]
async fn empty_bind_addr_means_loopback() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    let rule = ForwardRule {
        bind_addr: "   ".to_string(),
        ..local_rule(port, "remote.test", 80, true)
    };
    engine.start(vec![rule]);
    assert!(matches!(
        next_event(&mut rx).await.state,
        ForwardState::Listening
    ));
    let payload = b"loopback-bind";
    assert_eq!(write_and_echo(port, payload).await, payload);
    engine.stop();
}

// ---------------------------------------------------------------------------
// Forwards over a real channel, to an in-process russh server
// ---------------------------------------------------------------------------

/// The receive window of a channel, on both sides; small, so that a little
/// data uses it up.
const WINDOW: u32 = 64 * 1024;

/// What a [`Remote`] answers before it closes a channel.
const REFUSAL: &[u8] = b"too large";

/// Takes forwarded channels and hands them to the test. A channel the test
/// does not read gets no more window.
struct Remote {
    accepted: mpsc::UnboundedSender<Channel<server::Msg>>,
    /// Answer and close a channel once this many bytes came over it.
    refuse_after: Option<usize>,
    received: usize,
}

impl server::Handler for Remote {
    type Error = russh::Error;

    async fn auth_none(&mut self, _: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<server::Msg>,
        _: &str,
        _: u32,
        _: &str,
        _: u32,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = self.accepted.send(channel);
        reply.accept().await;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.received += data.len();
        if self
            .refuse_after
            .is_some_and(|after| self.received >= after)
        {
            session.data(channel, REFUSAL.to_vec())?;
            session.close(channel)?;
        }
        Ok(())
    }
}

/// One serving forward to a [`Remote`].
struct Forwarded {
    engine: ForwardEngine,
    events: mpsc::Receiver<ForwardEvent>,
    channels: mpsc::UnboundedReceiver<Channel<server::Msg>>,
    port: u16,
}

impl Forwarded {
    async fn new(refuse_after: Option<usize>) -> Self {
        let (accepted, channels) = mpsc::unbounded_channel();
        let remote = Remote {
            accepted,
            refuse_after,
            received: 0,
        };
        let mut config = server::Config::default();
        config.window_size = WINDOW;
        let mut seed = [0u8; 32];
        std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom").unwrap(), &mut seed)
            .unwrap();
        config.keys = vec![PrivateKey::from(Ed25519Keypair::from_seed(&seed))];
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            if let Ok(session) = server::run_stream(Arc::new(config), theirs, remote).await {
                let _ = session.await;
            }
        });
        let accept = Arc::new(|_: &_| HostKeyDecision::Accept);
        let verifier = HostKeyVerifier::new(HostKeyPolicy::Off, accept, None);
        let handler = AppClientHandler::new("server.test".into(), 22, verifier);
        let mut config = russh::client::Config::default();
        config.window_size = WINDOW;
        let mut handle = russh::client::connect_stream(Arc::new(config), ours, handler)
            .await
            .expect("connect to the in-process server");
        assert!(handle.authenticate_none("user").await.unwrap().success());
        let connection = SshConnection::new(handle, "server.test".into(), 22, "user".into());

        let (tx, mut events) = mpsc::channel(64);
        let engine = ForwardEngine::new(Arc::new(connection), tx);
        let port = free_port().await;
        engine.start(vec![local_rule(port, "service.test", 80, true)]);
        assert_eq!(next_event(&mut events).await.state, ForwardState::Listening);
        Self {
            engine,
            events,
            channels,
            port,
        }
    }

    /// A new connection through the forward, and its channel as the server
    /// has it.
    async fn connect(&mut self) -> (TcpStream, Channel<server::Msg>) {
        let client = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let channel = timeout(IO_WAIT, self.channels.recv())
            .await
            .expect("no channel was opened")
            .unwrap();
        self.expect_conns(1).await;
        (client, channel)
    }

    async fn expect_conns(&mut self, conns: u32) {
        let state = next_event(&mut self.events).await.state;
        assert_eq!(state, ForwardState::Active { conns });
    }
}

/// What the server gets over `channel`, up to the EOF.
async fn upload_at(channel: &mut Channel<server::Msg>) -> Vec<u8> {
    let mut upload = Vec::new();
    loop {
        let msg = timeout(IO_WAIT, channel.wait()).await;
        match msg.expect("the upload did not end") {
            Some(ChannelMsg::Data { data }) => upload.extend_from_slice(&data),
            Some(ChannelMsg::Eof) => return upload,
            Some(ChannelMsg::Close) | None => panic!("closed without an EOF"),
            Some(_) => {}
        }
    }
}

/// Wait for the forward to close `channel`.
async fn closed(channel: &mut Channel<server::Msg>) {
    let close = async {
        while let Some(msg) = channel.wait().await {
            if matches!(msg, ChannelMsg::Close) {
                break;
            }
        }
    };
    timeout(IO_WAIT, close)
        .await
        .expect("the channel was not closed");
}

/// What the client gets, up to the end of the connection or a reset.
async fn response_at(client: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
    let mut response = Vec::new();
    let _ = timeout(IO_WAIT, client.read_to_end(&mut response))
        .await
        .expect("the response did not end");
    response
}

/// A server may close a channel it has not read to the end, with window left
/// or not: a service that refuses an upload, say. Its answer arrives, the
/// write fails and the local connection closes.
#[tokio::test]
async fn an_upload_ends_when_the_server_closes_the_channel() {
    for refuse_after in [1, WINDOW as usize] {
        let mut forward = Forwarded::new(Some(refuse_after)).await;
        let (client, _unread) = forward.connect().await;
        let (mut response, mut upload) = client.into_split();
        // An upload with no end of its own.
        let writing = tokio::spawn(async move {
            let chunk = [0u8; 16 * 1024];
            while upload.write_all(&chunk).await.is_ok() {}
        });
        assert_eq!(response_at(&mut response).await, REFUSAL);
        forward.expect_conns(0).await;
        timeout(IO_WAIT, writing)
            .await
            .expect("the write did not fail")
            .unwrap();
        forward.engine.stop();
    }
}

/// The server ending its half leaves the other one open.
#[tokio::test]
async fn an_upload_goes_on_after_the_server_sends_eof() {
    let mut forward = Forwarded::new(None).await;
    let (client, mut channel) = forward.connect().await;
    let (mut response, mut upload) = client.into_split();
    channel.eof().await.unwrap();
    assert_eq!(response_at(&mut response).await, b"");

    // More than the window, which the server has to keep refilling.
    let sent = vec![7; 4 * WINDOW as usize];
    // The write half is dropped with the task, which ends the upload.
    let writing = tokio::spawn(async move { upload.write_all(&sent).await });
    assert_eq!(upload_at(&mut channel).await.len(), 4 * WINDOW as usize);
    writing.await.unwrap().unwrap();
    forward.expect_conns(0).await;
    closed(&mut channel).await;
    forward.engine.stop();
}

/// A client that ends its upload still gets the whole response, also from a
/// server that closes the channel right behind it.
#[tokio::test]
async fn a_response_goes_on_after_the_client_sends_eof() {
    let mut forward = Forwarded::new(None).await;
    let (mut client, mut channel) = forward.connect().await;
    client.write_all(b"request").await.unwrap();
    client.shutdown().await.unwrap();
    assert_eq!(upload_at(&mut channel).await, b"request");

    let serving = tokio::spawn(async move {
        let response = vec![9; 4 * WINDOW as usize];
        channel.data_bytes(response).await.unwrap();
        channel.close().await.unwrap();
    });
    assert_eq!(response_at(&mut client).await.len(), 4 * WINDOW as usize);
    serving.await.unwrap();
    forward.expect_conns(0).await;
    forward.engine.stop();
}

/// The channel is closed with its connection, also one that a stop cuts off.
#[tokio::test]
async fn a_connection_that_ends_closes_its_channel() {
    for stopped in [false, true] {
        let mut forward = Forwarded::new(None).await;
        let (mut client, mut channel) = forward.connect().await;
        if stopped {
            forward.engine.stop();
        } else {
            client.shutdown().await.unwrap();
            assert_eq!(upload_at(&mut channel).await, b"");
            channel.eof().await.unwrap();
        }
        closed(&mut channel).await;
        forward.engine.stop();
    }
}
