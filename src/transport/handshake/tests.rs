use std::sync::mpsc;
use std::task::Waker;

use russh::client::Handler;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{PrivateKey, PublicKeyOrCertificate};

use super::*;
use crate::store::model::HostKeyPolicy;
use crate::transport::hostkey::{HostKeyDecision, HostKeyVerifier};

const HOUR: Duration = Duration::from_secs(60 * 60);

/// The clock stands still while work is under way, however long the limit
/// has passed by then, and goes on where it stopped.
#[tokio::test(start_paused = true)]
async fn a_paused_clock_goes_on_where_it_stopped() {
    let clock = Arc::new(ServerClock::default());
    tokio::time::advance(HANDSHAKE_TIMEOUT - Duration::from_secs(10)).await;

    let (answer, answered) = mpsc::channel();
    let asking = Arc::clone(&clock);
    let prompt = tokio::task::spawn_blocking(move || {
        let _paused = asking.pause();
        answered.recv()
    });
    while clock.waited().is_some() {
        tokio::task::yield_now().await;
    }
    let mut limit = std::pin::pin!(clock.reaches(HANDSHAKE_TIMEOUT));
    tokio::time::advance(HOUR).await;
    assert!(
        limit
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending(),
        "the limit ran out during the prompt"
    );

    answer.send(()).unwrap();
    prompt.await.unwrap().unwrap();
    let resumed = Instant::now();
    limit.await;
    assert_eq!(resumed.elapsed().as_secs(), 10);
}

#[tokio::test(start_paused = true)]
async fn the_host_key_question_stops_the_clock() {
    let dir = tempfile::tempdir().unwrap();
    let verifier = HostKeyVerifier::new(
        HostKeyPolicy::Strict,
        Arc::new(|_| {
            // The first poll moves the time on.
            let advance = std::pin::pin!(tokio::time::advance(HOUR));
            let _ = advance.poll(&mut Context::from_waker(Waker::noop()));
            HostKeyDecision::AcceptAndSave
        }),
        Some(Arc::from(dir.path().join("known_hosts"))),
    );
    let clock = Arc::new(ServerClock::default());
    let started = Instant::now();
    let mut handler =
        AppClientHandler::new("box.test".into(), 22, verifier).with_clock(Arc::clone(&clock));
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]));
    let accepted = handler
        .check_server_key(&PublicKeyOrCertificate::PublicKey {
            key: key.public_key().clone(),
            hash_alg: None,
        })
        .await;
    assert!(accepted.unwrap());
    assert!(started.elapsed() >= HOUR, "the question was not asked");
    assert!(clock.waited().unwrap() < Duration::from_secs(1));
}
