//! A host-key question waits on the user without holding up the runtime
//! (doc 04 §Connection supervisor). Runs against an in-process russh server;
//! needs no sshd.

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use russh::server::{self, Auth};
use tokio::net::TcpListener;

use wayterm::store::model::HostKeyPolicy;
use wayterm::transport::hostkey::{HostKeyDecision, HostKeyVerifier};
use wayterm::transport::supervisor::{ConnectParams, ConnectionSupervisor, HopAuth};

/// How long the test waits for the question and the question for its answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(20);

/// Accepts any password.
struct Server;

impl server::Handler for Server {
    type Error = russh::Error;

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }
}

async fn start_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = server::Config::default();
    config.keys.push(common::host_key());
    let config = Arc::new(config);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let config = Arc::clone(&config);
            tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, stream, Server).await {
                    let _ = session.await;
                }
            });
        }
    });
    addr
}

/// The runtime has one worker, as on a one-CPU machine. Whatever it runs
/// while the user reads the question shows that the question does not hold it.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn an_open_host_key_question_holds_no_runtime_worker() {
    let addr = start_server().await;
    let dir = tempfile::tempdir().unwrap();
    let (asked_tx, asked) = mpsc::channel();
    let (answer, answers) = mpsc::channel();
    let answers = Mutex::new(answers);
    let auth = HopAuth {
        verifier: HostKeyVerifier::new(
            HostKeyPolicy::Strict,
            Arc::new(move |_| {
                asked_tx.send(()).unwrap();
                // Bounded, so that a failing run still ends.
                let answer = answers.lock().unwrap().recv_timeout(ANSWER_WITHIN);
                answer.unwrap_or(HostKeyDecision::Reject)
            }),
            Some(Arc::from(dir.path().join("known_hosts"))),
        ),
        ..common::password_auth("any")
    };
    let params = ConnectParams {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "user".into(),
    };
    let dial = tokio::spawn(async move {
        ConnectionSupervisor::new()
            .get_or_connect(&params, &auth)
            .await
    });
    // These block this thread, which is not the worker.
    asked.recv_timeout(ANSWER_WITHIN).expect("the question");

    let (ran_tx, ran) = mpsc::channel();
    tokio::spawn(async move {
        let _ = ran_tx.send(());
    });
    let ran = ran.recv_timeout(Duration::from_secs(2));
    answer.send(HostKeyDecision::AcceptAndSave).unwrap();

    ran.expect("the open question holds the only runtime worker");
    dial.await.expect("the dial's task").expect("connected");
}
