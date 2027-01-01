//! A jumped session and its bastion, through the app's own dial
//! (`dial_with_jump`) against in-process russh servers that play the hops
//! (doc 04 §Jump hosts). Needs no sshd.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use russh::Channel;
use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use wayterm::store::model::SessionConfig;
use wayterm::transport::jump::dial_with_jump;
use wayterm::transport::supervisor::{ConnectionSupervisor, Keepalive};

/// Comfortably past the supervisor's 250 ms release poll.
const RELEASE_WINDOW: Duration = Duration::from_secs(1);

/// Far more than any step in here takes, and than the keepalives below.
const LIMIT: Duration = Duration::from_secs(15);

/// A test's hold on the direct-tcpip bridges, to make one go wrong.
#[derive(Clone, Default)]
struct Bridge {
    /// Stop reading the channel.
    stall: CancellationToken,
    /// Then close it.
    close: CancellationToken,
}

/// Accepts any password and session channel, and bridges direct-tcpip
/// channels to the address they name.
#[derive(Default)]
struct Server {
    channels: Vec<Channel<Msg>>,
    bridge: Bridge,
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

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let address = format!("{host_to_connect}:{port_to_connect}");
        reply.accept().await;
        let (bridge, server, id) = (self.bridge.clone(), session.handle(), channel.id());
        tokio::spawn(async move {
            let mut outbound = TcpStream::connect(address).await.unwrap();
            let mut inbound = channel.into_stream();
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => return,
                () = bridge.stall.cancelled() => {}
            }
            bridge.close.cancelled().await;
            let _ = server.close(id).await;
            // `inbound` stays, unread: dropping it could hand window back.
            std::future::pending::<()>().await;
        });
        Ok(())
    }
}

/// The server's port, and a count of its live SSH sessions.
async fn start_server() -> (u16, Arc<AtomicUsize>) {
    start_server_with(server::Config::default(), Bridge::default()).await
}

/// The same, with `config` and the test's hold on its bridges.
async fn start_server_with(mut config: server::Config, bridge: Bridge) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    config.keys.push(common::host_key());
    let config = Arc::new(config);
    let live = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&live);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let config = Arc::clone(&config);
            let count = Arc::clone(&count);
            count.fetch_add(1, Ordering::SeqCst);
            let handler = Server {
                bridge: bridge.clone(),
                ..Server::default()
            };
            tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, stream, handler).await {
                    let _ = session.await;
                }
                count.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    (port, live)
}

fn session(id: i64, jump_session_id: Option<i64>, port: u16) -> SessionConfig {
    SessionConfig {
        id,
        name: format!("session-{id}"),
        host: Some("127.0.0.1".to_string()),
        port: Some(port),
        username: Some("user".to_string()),
        jump_session_id,
        ..SessionConfig::default()
    }
}

#[tokio::test]
async fn a_jumped_session_holds_its_bastion_until_it_is_dropped() {
    let (port, live) = start_server().await;
    let supervisor = ConnectionSupervisor::new();
    let auth = common::password_auth("any");

    let target = dial_with_jump(
        &supervisor,
        &session(1, None, port),
        &auth,
        &session(2, Some(1), port),
        &auth,
    )
    .await
    .expect("jump dial failed");

    tokio::time::sleep(RELEASE_WINDOW).await;
    target
        .open_session_channel()
        .await
        .expect("the target must outlive the bastion's release poll");
    assert_eq!(live.load(Ordering::SeqCst), 2, "bastion and target");

    drop(target);
    timeout(Duration::from_secs(10), async {
        while live.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("dropping the target must release the bastion");
}

/// A jump host can close the channel while more than a window is still on its
/// way, as one does whose own link to the target has died. The jumped session
/// ends then: its keepalives cannot end it while it waits to send.
#[tokio::test]
async fn a_jump_channel_closed_mid_upload_ends_the_jumped_session() {
    let bridge = Bridge::default();
    let mut small_window = server::Config::default();
    small_window.window_size = 64 * 1024;
    let (bastion, _) = start_server_with(small_window, bridge.clone()).await;
    // The target takes far more than the jump channel does, unread.
    let (port, _) = start_server().await;
    let supervisor = ConnectionSupervisor::new();
    let mut auth = common::password_auth("any");
    auth.keepalive = Keepalive {
        interval: Some(Duration::from_secs(2)),
        max: 2,
    };
    let (jump, jumped) = (session(1, None, bastion), session(2, Some(1), port));
    let dial = dial_with_jump(&supervisor, &jump, &auth, &jumped, &auth);
    let target = timeout(LIMIT, dial)
        .await
        .expect("the dial hangs")
        .expect("jump dial failed");
    let channel = timeout(LIMIT, target.open_session_channel())
        .await
        .expect("the channel open hangs")
        .expect("a channel");

    bridge.stall.cancel();
    // More than the jump channel takes, so the rest waits in the session,
    // and in time so does this.
    let upload = tokio::spawn(async move {
        for _ in 0..256 {
            if channel.data_bytes(vec![0u8; 4096]).await.is_err() {
                break;
            }
        }
        channel
    });
    sleep(Duration::from_millis(500)).await;
    bridge.close.cancel();

    timeout(LIMIT, async {
        while !target.is_closed() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the jumped session outlived its channel");
    timeout(LIMIT, upload)
        .await
        .expect("the upload still waits")
        .expect("its task");
}
