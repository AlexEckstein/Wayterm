use std::sync::mpsc;
use std::task::Waker;

use russh::client::Handler;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{PrivateKey, PublicKeyOrCertificate};
use tokio::net::{TcpListener, TcpSocket};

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

/// A listener nobody accepts from, its queue full: what else is sent there is
/// dropped, as by a firewall.
fn silent_listener() -> (TcpListener, std::net::TcpStream) {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
    let listener = socket.listen(0).unwrap();
    let queued = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    (listener, queued)
}

/// A name may lead to an address that answers nothing, an IPv6 one behind a
/// broken route say, and to one that works.
#[tokio::test]
async fn a_silent_address_leaves_time_for_the_next() {
    let (silent, _queued) = silent_listener();
    let live = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addresses = [silent.local_addr().unwrap(), live.local_addr().unwrap()];
    let params = ConnectParams {
        host: "box.test".into(),
        port: 22,
        username: "user".into(),
    };
    // In real time: the kernel answers the second address at its own pace.
    let handshake = Handshake {
        limit: Duration::from_secs(2),
        ..Handshake::start(&params)
    };

    let socket = handshake
        .within(handshake.first_to_accept(&addresses))
        .await
        .expect("the silent address used up the whole limit")
        .expect("connected");
    assert_eq!(socket.peer_addr().unwrap(), addresses[1]);
}

/// However many addresses there are, the limit is for all of them.
#[tokio::test]
async fn silent_addresses_share_one_limit() {
    let (first, _queued) = silent_listener();
    let (second, _also_queued) = silent_listener();
    let addresses = [first.local_addr().unwrap(), second.local_addr().unwrap()];
    let params = ConnectParams {
        host: "box.test".into(),
        port: 22,
        username: "user".into(),
    };
    let handshake = Handshake {
        limit: Duration::from_secs(2),
        ..Handshake::start(&params)
    };

    let started = Instant::now();
    let result = handshake
        .within(handshake.first_to_accept(&addresses))
        .await;
    assert_eq!(
        result.expect_err("nothing answered").to_string(),
        "timed out after 2 s waiting for box.test:22"
    );
    assert!(started.elapsed() < Duration::from_secs(4));
}
