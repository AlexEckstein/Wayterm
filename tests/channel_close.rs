//! An SSH terminal's channel closes when its transport goes, while the
//! shared connection stays up for its other consumers (doc 04
//! §SSHTransport). Runs against an in-process russh server; needs no sshd.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
use russh::{Channel, ChannelId};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;

use wayterm::transport::ssh::SSHTransport;
use wayterm::transport::supervisor::{ConnectParams, ConnectionSupervisor};
use wayterm::transport::types::Transport;

/// Accepts any password and any session channel, and reports every channel
/// the client closes.
struct Server {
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

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = self.closed.send(channel);
        Ok(())
    }
}

async fn start_server() -> (SocketAddr, mpsc::UnboundedReceiver<ChannelId>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = server::Config::default();
    config.keys.push(common::host_key());
    let config = Arc::new(config);
    let (closed, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let config = Arc::clone(&config);
            let handler = Server {
                closed: closed.clone(),
                channels: Vec::new(),
            };
            tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, stream, handler).await {
                    let _ = session.await;
                }
            });
        }
    });
    (addr, rx)
}

fn params(addr: SocketAddr) -> ConnectParams {
    ConnectParams {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "user".into(),
    }
}

async fn connected_transport(supervisor: &ConnectionSupervisor, addr: SocketAddr) -> SSHTransport {
    let conn = supervisor
        .get_or_connect(&params(addr), &common::password_auth("any"))
        .await
        .expect("connect to the in-process server");
    let (tx, _rx) = mpsc::channel(16);
    let mut transport = SSHTransport::new(conn, tx, 24, 80);
    transport
        .connect()
        .await
        .expect("open the terminal channel");
    transport
}

async fn next_close(closed: &mut mpsc::UnboundedReceiver<ChannelId>) -> Option<ChannelId> {
    timeout(Duration::from_secs(5), closed.recv())
        .await
        .ok()
        .flatten()
}

#[tokio::test]
async fn disconnect_closes_the_channel_and_keeps_the_shared_connection() {
    let (addr, mut closed) = start_server().await;
    let supervisor = ConnectionSupervisor::new();
    let mut transport = connected_transport(&supervisor, addr).await;
    // Another consumer of the pooled connection, as the SFTP sidebar is.
    let shared = supervisor
        .get_or_connect(&params(addr), &common::password_auth("any"))
        .await
        .expect("the pooled connection");

    transport.disconnect().await.expect("disconnect");

    assert!(
        next_close(&mut closed).await.is_some(),
        "the server must see the terminal's channel close"
    );
    assert!(!shared.is_closed());
    shared
        .open_session_channel()
        .await
        .expect("the shared connection still carries channels");
}

#[tokio::test]
async fn dropping_a_connected_transport_closes_its_channel() {
    let (addr, mut closed) = start_server().await;
    let supervisor = ConnectionSupervisor::new();
    let transport = connected_transport(&supervisor, addr).await;
    let shared = supervisor
        .get_or_connect(&params(addr), &common::password_auth("any"))
        .await
        .expect("the pooled connection");

    drop(transport);

    assert!(
        next_close(&mut closed).await.is_some(),
        "a dropped transport must still close its channel"
    );
    assert!(!shared.is_closed());
}
