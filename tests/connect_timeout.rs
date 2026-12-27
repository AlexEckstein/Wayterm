//! The time limit on reaching an SSH server (doc 04 §Connect timeout),
//! against in-process listeners. Needs no sshd. The tests that wait it out
//! run on paused time, which jumps ahead even while bytes are on their way,
//! so [`hold_clock`] stops it until the server has nothing left to say.

mod common;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Waker};
use std::time::Duration;

use russh::Channel;
use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};
use tokio::time::{Instant, timeout};
use zeroize::Zeroizing;

use wayterm::store::model::{HostKeyPolicy, SessionConfig, SshOptions};
use wayterm::transport::connection::SshConnection;
use wayterm::transport::credentials::{CredentialManager, PromptSource};
use wayterm::transport::handshake::HANDSHAKE_TIMEOUT;
use wayterm::transport::hostkey::{HostKeyDecision, HostKeyVerifier};
use wayterm::transport::jump::dial_with_jump;
use wayterm::transport::supervisor::{ConnectParams, ConnectionSupervisor, HopAuth};
use wayterm::transport::types::TransportError;

/// Far more than any dial may take.
const FOREVER: Duration = Duration::from_secs(60 * 60);

/// Keep paused time from moving on its own until the sender is dropped: it
/// stands still while a blocking task runs.
fn hold_clock() -> std::sync::mpsc::Sender<()> {
    let (hold, held) = std::sync::mpsc::channel();
    tokio::task::spawn_blocking(move || held.recv());
    hold
}

/// Move paused time on by `time` in the middle of blocking code, as a user
/// taking that long over a prompt does.
fn time_passes(time: Duration) {
    let advance = std::pin::pin!(tokio::time::advance(time));
    let _ = advance.poll(&mut Context::from_waker(Waker::noop()));
}

/// A server that sends its greeting and nothing more.
struct Silent {
    addr: SocketAddr,
    /// The client has sent all it can without an answer.
    stalled: Arc<Notify>,
    /// The client has closed the connection.
    closed: Arc<Notify>,
}

const NOTHING: &[u8] = b"";
const IDENTIFICATION: &[u8] = b"SSH-2.0-silent\r\n";

impl Silent {
    async fn start(greeting: &'static [u8]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stalled, closed) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (on_stall, on_close) = (Arc::clone(&stalled), Arc::clone(&closed));
        // Its identification line, or that and the start of its key exchange.
        let expected = if greeting.is_empty() { 1 } else { 200 };
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(greeting).await.unwrap();
            let mut received = 0;
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = stream.read(&mut buf).await {
                received += n;
                if received >= expected {
                    on_stall.notify_one();
                }
            }
            on_close.notify_one();
        });
        Self {
            addr,
            stalled,
            closed,
        }
    }
}

/// The server never says whether it reached this host.
const UNANSWERED: &str = "unanswered.test";

/// Takes any password, and bridges direct-tcpip channels except to
/// [`UNANSWERED`].
#[derive(Clone)]
struct Server {
    /// Paused time that passes before a password is answered.
    password_takes: Duration,
    /// A password is answered with a permit in hand.
    sign_in: Arc<Semaphore>,
    /// How many passwords have arrived.
    passwords: Arc<AtomicUsize>,
    /// Told of a channel request for [`UNANSWERED`].
    unanswered: Arc<Notify>,
    live: Arc<AtomicUsize>,
}

impl server::Handler for Server {
    type Error = russh::Error;

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        self.passwords.fetch_add(1, Ordering::SeqCst);
        if !self.password_takes.is_zero() {
            time_passes(self.password_takes);
        }
        let _permit = self.sign_in.acquire().await.unwrap();
        Ok(Auth::Accept)
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if host_to_connect == UNANSWERED {
            self.unanswered.notify_one();
            tokio::spawn(async move {
                let _held = reply;
                std::future::pending::<()>().await;
            });
            return Ok(());
        }
        let address = format!("{host_to_connect}:{port_to_connect}");
        reply.accept().await;
        tokio::spawn(async move {
            let mut outbound = TcpStream::connect(address).await.unwrap();
            let mut inbound = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
        });
        Ok(())
    }
}

impl Server {
    fn new() -> Self {
        Self {
            password_takes: Duration::ZERO,
            sign_in: Arc::new(Semaphore::new(8)),
            passwords: Arc::default(),
            unanswered: Arc::default(),
            live: Arc::default(),
        }
    }

    async fn start(&self) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut config = server::Config::default();
        config.keys.push(common::host_key());
        config.inactivity_timeout = None;
        // A refused `none` request would wait on the held clock.
        config.auth_rejection_time = Duration::ZERO;
        let config = Arc::new(config);
        let server = self.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (config, handler) = (Arc::clone(&config), server.clone());
                let live = Arc::clone(&server.live);
                live.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    if let Ok(session) = server::run_stream(config, stream, handler).await {
                        let _ = session.await;
                    }
                    live.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        addr
    }
}

/// Until `count` reads `expected`.
async fn reaches(count: &AtomicUsize, expected: usize) {
    let reached = timeout(Duration::from_secs(20), async {
        while count.load(Ordering::SeqCst) != expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    assert!(
        reached.await.is_ok(),
        "still {} after 20 s, expected {expected}",
        count.load(Ordering::SeqCst)
    );
}

fn params(addr: SocketAddr) -> ConnectParams {
    ConnectParams {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "user".into(),
    }
}

fn session(id: i64, addr: SocketAddr) -> SessionConfig {
    SessionConfig {
        id,
        name: format!("session-{id}"),
        host: Some(addr.ip().to_string()),
        port: Some(addr.port()),
        username: Some("user".to_string()),
        ..SessionConfig::default()
    }
}

/// `dial`, whose server is silent from `stalled` on, gives up after the
/// limit with an error the reconnect driver retries (anything but
/// `Cancelled`) that names the server it waited for.
async fn assert_times_out(
    dial: impl Future<Output = Result<Arc<SshConnection>, TransportError>>,
    stalled: &Notify,
    server: &str,
) {
    let started = Instant::now();
    let hold = hold_clock();
    let release = async {
        stalled.notified().await;
        drop(hold);
    };
    let (result, ()) = tokio::join!(timeout(FOREVER, dial), release);
    assert_eq!(started.elapsed().as_secs(), HANDSHAKE_TIMEOUT.as_secs());
    match result.expect("the dial never ended") {
        Err(TransportError::ConnectionFailed(why)) => {
            assert_eq!(why, format!("timed out after 30 s waiting for {server}"));
        }
        other => panic!("expected a timeout, got {other:?}"),
    }
}

/// Silent from the start, or only once the key exchange has begun: that
/// runs in russh's own task, which must end too.
#[tokio::test(start_paused = true)]
async fn a_silent_server_times_out() {
    for greeting in [NOTHING, IDENTIFICATION] {
        let silent = Silent::start(greeting).await;
        let supervisor = ConnectionSupervisor::new();
        let (params, auth) = (params(silent.addr), common::password_auth("any"));
        assert_times_out(
            supervisor.get_or_connect(&params, &auth),
            &silent.stalled,
            &silent.addr.to_string(),
        )
        .await;
        timeout(FOREVER, silent.closed.notified())
            .await
            .expect("the socket was left open");
    }
}

#[tokio::test]
async fn a_dropped_dial_closes_its_socket() {
    for greeting in [NOTHING, IDENTIFICATION] {
        let silent = Silent::start(greeting).await;
        let supervisor = ConnectionSupervisor::new();
        let (params, auth) = (params(silent.addr), common::password_auth("any"));
        tokio::select! {
            result = supervisor.get_or_connect(&params, &auth) => {
                panic!("a silent server cannot settle the dial: {result:?}");
            }
            () = silent.stalled.notified() => {}
        }
        timeout(Duration::from_secs(10), silent.closed.notified())
            .await
            .expect("the socket was left open");
    }
}

/// Neither the user's time at the host-key and password prompts nor a slow
/// authentication counts.
#[tokio::test(start_paused = true)]
async fn prompts_and_authentication_do_not_count() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server {
        password_takes: FOREVER,
        ..Server::new()
    };
    let addr = server.start().await;
    let slow_user = HopAuth {
        verifier: HostKeyVerifier::new(
            HostKeyPolicy::Strict,
            Arc::new(|_| {
                time_passes(FOREVER);
                HostKeyDecision::AcceptAndSave
            }),
            Some(Arc::from(dir.path().join("known_hosts"))),
        ),
        creds: CredentialManager::new(vec![Box::new(PromptSource::new(Arc::new(|_, _| {
            time_passes(FOREVER);
            Some(Zeroizing::new(b"any".to_vec()))
        })))]),
        ..common::password_auth("any")
    };

    let started = Instant::now();
    let _hold = hold_clock();
    let connected = ConnectionSupervisor::new()
        .get_or_connect(&params(addr), &slow_user)
        .await;
    assert!(connected.is_ok(), "{:?}", connected.err());
    assert!(
        started.elapsed() >= FOREVER * 3,
        "a prompt was not asked, or the password not sent"
    );
}

/// A jumped target has the limit to itself, the jump host's answer to the
/// channel request included, and lets go of the jump host when it runs out.
#[tokio::test(start_paused = true)]
async fn a_silent_target_behind_a_jump_host_times_out() {
    let server = Server::new();
    let bastion = session(1, server.start().await);
    let supervisor = ConnectionSupervisor::new();
    let auth = common::password_auth("any");

    let silent = Silent::start(IDENTIFICATION).await;
    let target = SessionConfig {
        jump_session_id: Some(1),
        ..session(2, silent.addr)
    };
    assert_times_out(
        dial_with_jump(&supervisor, &bastion, &auth, &target, &auth),
        &silent.stalled,
        &silent.addr.to_string(),
    )
    .await;
    timeout(FOREVER, silent.closed.notified())
        .await
        .expect("the channel was left open");

    // No answer is no refusal, so it does not start the `ssh -W` fallback.
    let target = SessionConfig {
        host: Some(UNANSWERED.to_string()),
        ssh_options: Some(SshOptions {
            ssh_w_fallback: true,
            ..SshOptions::default()
        }),
        ..target
    };
    assert_times_out(
        dial_with_jump(&supervisor, &bastion, &auth, &target, &auth),
        &server.unanswered,
        &format!("{UNANSWERED}:{}", silent.addr.port()),
    )
    .await;
    reaches(&server.live, 0).await;
}

/// Two tabs dialing one host each run their own dial.
#[tokio::test]
async fn dropping_one_dial_leaves_another_to_the_same_host_alone() {
    let server = Server {
        sign_in: Arc::new(Semaphore::new(0)),
        ..Server::new()
    };
    let params = params(server.start().await);
    let supervisor = ConnectionSupervisor::new();
    let auth = common::password_auth("any");
    let kept = supervisor.get_or_connect(&params, &auth);
    let drop_the_other = async {
        tokio::select! {
            result = supervisor.get_or_connect(&params, &auth) => {
                panic!("no password is answered yet: {result:?}");
            }
            () = reaches(&server.passwords, 2) => {}
        }
        // The server hears of it once the password is answered.
        server.sign_in.add_permits(2);
        reaches(&server.live, 1).await;
    };
    let (kept, ()) = tokio::join!(kept, drop_the_other);
    assert!(!kept.expect("the other dial goes on").is_closed());
}
