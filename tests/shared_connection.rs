//! Consumers of one shared connection do not wait on each other (doc 04
//! §Connection supervisor). Runs against an in-process russh server; needs
//! no sshd.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
use russh::{Channel, ChannelId};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;

use wayterm::transport::connection::SshConnection;
use wayterm::transport::supervisor::{ConnectParams, ConnectionSupervisor};

/// Far more than any answer in here takes.
const LIMIT: Duration = Duration::from_secs(5);

/// The server never says whether it reached this host.
const UNANSWERED: &str = "unanswered.test";

/// Accepts any password and channel, except a direct-tcpip one to
/// [`UNANSWERED`], which it holds and reports. Reports the channels the
/// client closes too.
struct Server {
    held: mpsc::UnboundedSender<(ChannelId, ChannelOpenHandle)>,
    closed: mpsc::UnboundedSender<ChannelId>,
    channels: Vec<Channel<Msg>>,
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
        _port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let id = channel.id();
        self.channels.push(channel);
        if host_to_connect == UNANSWERED {
            let _ = self.held.send((id, reply));
        } else {
            reply.accept().await;
        }
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = self.closed.send(channel);
        Ok(())
    }
}

/// What the server saw.
struct Seen {
    /// The requests it is holding.
    held: mpsc::UnboundedReceiver<(ChannelId, ChannelOpenHandle)>,
    closed: mpsc::UnboundedReceiver<ChannelId>,
    /// Sessions that have ended.
    ended: mpsc::UnboundedReceiver<()>,
}

async fn start_server() -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = server::Config::default();
    config.keys.push(common::host_key());
    let config = Arc::new(config);
    let (held, holding) = mpsc::unbounded_channel();
    let (closed, closing) = mpsc::unbounded_channel();
    let (ended, ending) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let config = Arc::clone(&config);
            let handler = Server {
                held: held.clone(),
                closed: closed.clone(),
                channels: Vec::new(),
            };
            let ended = ended.clone();
            tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, stream, handler).await {
                    let _ = session.await;
                }
                let _ = ended.send(());
            });
        }
    });
    let seen = Seen {
        held: holding,
        closed: closing,
        ended: ending,
    };
    (addr, seen)
}

async fn connect(addr: SocketAddr) -> Arc<SshConnection> {
    let params = ConnectParams {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "user".into(),
    };
    ConnectionSupervisor::new()
        .get_or_connect(&params, &common::password_auth("any"))
        .await
        .expect("connect to the in-process server")
}

/// A forward to a target that drops packets is answered only once sshd gives
/// up on it, minutes later. Until then the other consumers carry on.
#[tokio::test]
async fn an_unanswered_channel_open_holds_up_no_other_use() {
    let (addr, mut server) = start_server().await;
    let conn = connect(addr).await;

    let pending = tokio::spawn({
        let conn = Arc::clone(&conn);
        async move { conn.open_direct_tcpip(UNANSWERED, 1).await }
    });
    let _reply = server.held.recv().await.expect("the request");

    timeout(LIMIT, conn.open_direct_tcpip("127.0.0.1", 1))
        .await
        .expect("another forward waited for the unanswered one")
        .expect("another forward");
    timeout(LIMIT, conn.open_session_channel())
        .await
        .expect("a terminal waited for the unanswered forward")
        .expect("a session channel");
    assert!(!conn.is_closed());

    timeout(LIMIT, conn.disconnect())
        .await
        .expect("disconnect waited for the unanswered forward")
        .expect("disconnect");
    let pending = timeout(LIMIT, pending)
        .await
        .expect("the unanswered open outlived the session")
        .expect("its task");
    assert!(pending.is_err(), "nothing answered it");
    timeout(LIMIT, async {
        while !conn.is_closed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the ended session still counts as open");
}

/// A stopped forward, or a dial that was cancelled or timed out, gives up on
/// its channel before the server has confirmed it.
#[tokio::test]
async fn a_channel_confirmed_after_its_caller_gave_up_is_closed() {
    let (addr, mut server) = start_server().await;
    let conn = connect(addr).await;

    let pending = tokio::spawn({
        let conn = Arc::clone(&conn);
        async move { conn.open_direct_tcpip(UNANSWERED, 1).await }
    });
    let (id, reply) = server.held.recv().await.expect("the request");
    pending.abort();
    assert!(pending.await.is_err(), "the caller has gone");
    reply.accept().await;

    let closed = timeout(LIMIT, server.closed.recv())
        .await
        .expect("the channel was left open");
    assert_eq!(closed, Some(id));
    assert!(!conn.is_closed(), "the connection goes on");
}

/// The open that still waits for its answer holds the session, not the
/// connection: letting go of the connection ends both. No pool holds this one,
/// as none holds a jumped connection.
#[tokio::test]
async fn an_unanswered_open_does_not_keep_a_released_connection_up() {
    let (addr, mut server) = start_server().await;
    let (host, port) = (addr.ip().to_string(), addr.port());
    let handle = common::connect_raw_to(&host, port).await;
    let conn = Arc::new(SshConnection::new(handle, host, port, "user".into()));
    let auth = common::password_auth("any");
    conn.authenticate(&auth.method, &auth.creds, auth.responder)
        .await
        .expect("sign in");

    let pending = tokio::spawn({
        let conn = Arc::clone(&conn);
        async move { conn.open_direct_tcpip(UNANSWERED, 1).await }
    });
    let _request = server.held.recv().await.expect("the request");
    pending.abort();
    assert!(pending.await.is_err(), "the caller has gone");
    drop(conn);

    timeout(LIMIT, server.ended.recv())
        .await
        .expect("the session outlived its connection");
}
