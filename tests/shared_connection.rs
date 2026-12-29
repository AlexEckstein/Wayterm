//! Consumers of one shared connection do not wait on each other (doc 04
//! §Connection supervisor). Runs against an in-process russh server; needs
//! no sshd.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use russh::Channel;
use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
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
/// [`UNANSWERED`], which it holds and reports.
struct Server {
    held: mpsc::UnboundedSender<ChannelOpenHandle>,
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
        self.channels.push(channel);
        if host_to_connect == UNANSWERED {
            let _ = self.held.send(reply);
        } else {
            reply.accept().await;
        }
        Ok(())
    }
}

/// The server's address, and the requests it is holding.
async fn start_server() -> (SocketAddr, mpsc::UnboundedReceiver<ChannelOpenHandle>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = server::Config::default();
    config.keys.push(common::host_key());
    let config = Arc::new(config);
    let (held, holding) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let config = Arc::clone(&config);
            let handler = Server {
                held: held.clone(),
                channels: Vec::new(),
            };
            tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, stream, handler).await {
                    let _ = session.await;
                }
            });
        }
    });
    (addr, holding)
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
    let (addr, mut holding) = start_server().await;
    let conn = connect(addr).await;

    let pending = tokio::spawn({
        let conn = Arc::clone(&conn);
        async move { conn.open_direct_tcpip(UNANSWERED, 1).await }
    });
    let _reply = holding.recv().await.expect("the request");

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
