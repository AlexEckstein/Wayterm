//! Servers that speak only a key exchange russh leaves out of its default
//! offer (doc 04 §Key exchange), against an in-process russh server. Needs
//! no sshd.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use russh::kex::{DH_G16_SHA512, DH_G18_SHA512, Name};
use russh::server::{self, Auth};
use tokio::net::TcpListener;

use wayterm::transport::supervisor::{ConnectParams, ConnectionSupervisor};

struct Server;

impl server::Handler for Server {
    type Error = russh::Error;

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }
}

/// A server that accepts one connection and only the `group` key exchange.
async fn start_server(group: Name) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = server::Config::default();
    config.preferred.kex = vec![group].into();
    config.keys.push(common::host_key());
    let config = Arc::new(config);
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        if let Ok(session) = server::run_stream(config, stream, Server).await {
            let _ = session.await;
        }
    });
    addr
}

#[tokio::test]
async fn a_server_with_only_dh_group_16_or_18_connects() {
    for group in [DH_G16_SHA512, DH_G18_SHA512] {
        let addr = start_server(group).await;
        let params = ConnectParams {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: "user".into(),
        };
        let connected = ConnectionSupervisor::new()
            .get_or_connect(&params, &common::password_auth("any"))
            .await;
        assert!(connected.is_ok(), "{group:?}: {:?}", connected.err());
    }
}
