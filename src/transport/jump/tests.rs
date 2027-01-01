use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::store::model::HostKeyPolicy;
use crate::transport::connection::AuthMethod;
use crate::transport::credentials::CredentialManager;
use crate::transport::hop::tests::session;
use crate::transport::hostkey::{HostKeyDecision, HostKeyVerifier};
use crate::transport::supervisor::Keepalive;

fn verifier() -> HostKeyVerifier {
    HostKeyVerifier::new(
        HostKeyPolicy::Off,
        Arc::new(|_| HostKeyDecision::Accept),
        None,
    )
}

#[test]
fn chain_allows_a_single_hop() {
    let jump = session(1, "bastion", None);
    let target = SessionConfig {
        jump_session_id: Some(1),
        ..session(2, "inner", None)
    };
    check_jump_chain(&jump, &target).unwrap();
}

#[test]
fn chain_rejects_depth_greater_than_one() {
    let jump = SessionConfig {
        jump_session_id: Some(9),
        ..session(1, "bastion", None)
    };
    let target = session(2, "inner", None);
    let err = check_jump_chain(&jump, &target).unwrap_err();
    assert!(
        matches!(err, TransportError::ConnectionFailed(ref msg) if msg.contains("depth")),
        "must name depth, got: {err}"
    );
}

#[test]
fn chain_rejects_self_jump() {
    let row = session(1, "itself", None);
    let err = check_jump_chain(&row, &row).unwrap_err();
    assert!(
        matches!(err, TransportError::ConnectionFailed(ref msg) if msg.contains("itself")),
        "must refuse self-jump, got: {err}"
    );
}

#[test]
fn ssh_w_argv_carries_no_secrets() {
    let jump = ConnectParams {
        host: "bastion.test".to_string(),
        port: 2222,
        username: "jumpuser".to_string(),
    };
    let argv = ssh_w_argv(&jump, "inner.test", 2202);
    assert_eq!(
        argv,
        vec![
            "-W",
            "inner.test:2202",
            "-o",
            "BatchMode=yes",
            "-p",
            "2222",
            "--",
            "jumpuser@bastion.test"
        ]
    );
    // Default port omits -p; either way no credential material appears.
    let default_port = ConnectParams {
        port: 22,
        ..jump.clone()
    };
    let argv = ssh_w_argv(&default_port, "inner.test", 22);
    assert_eq!(
        argv,
        vec![
            "-W",
            "inner.test:22",
            "-o",
            "BatchMode=yes",
            "--",
            "jumpuser@bastion.test"
        ]
    );
    for secret in ["s3cr3t-password", "passphrase"] {
        assert!(
            !argv.iter().any(|a| a.contains(secret)),
            "secret material must never reach the child argv"
        );
    }
    // BatchMode=yes is positional after -W in both shapes above; assert
    // it outright so a reorder cannot silently drop the no-prompt guard.
    for argv in [
        ssh_w_argv(&jump, "inner.test", 2202),
        ssh_w_argv(&default_port, "inner.test", 22),
    ] {
        assert!(
            argv.windows(2).any(|pair| pair == ["-o", "BatchMode=yes"]),
            "ssh -W must never prompt on a tty Wayterm does not own: {argv:?}"
        );
    }
}

/// `-W 2001:db8::10:22` is a "Bad stdio forwarding specification" to `ssh`:
/// an IPv6 target goes in brackets, once.
#[test]
fn ssh_w_argv_brackets_an_ipv6_target() {
    let jump = ConnectParams {
        host: "bastion.test".to_string(),
        port: 22,
        username: "jumpuser".to_string(),
    };
    for (host, destination) in [
        ("2001:db8::10", "[2001:db8::10]:22"),
        ("[2001:db8::10]", "[2001:db8::10]:22"),
        ("::1", "[::1]:22"),
        ("192.0.2.7", "192.0.2.7:22"),
    ] {
        let argv = ssh_w_argv(&jump, host, 22);
        assert_eq!(argv[..2], ["-W", destination], "{host}");
    }
}

/// A stored user name is data: one shaped like an option must reach `ssh`
/// as part of the destination, after the `--` that ends its options.
#[test]
fn ssh_w_argv_never_lets_the_destination_read_as_an_option() {
    let jump = ConnectParams {
        host: "bastion.test".to_string(),
        port: 22,
        username: "-oProxyCommand=touch /tmp/owned".to_string(),
    };
    let argv = ssh_w_argv(&jump, "inner.test", 22);
    let end_of_options = argv.iter().position(|arg| arg == "--").expect("a `--`");
    assert_eq!(
        argv[end_of_options + 1..],
        ["-oProxyCommand=touch /tmp/owned@bastion.test"]
    );
}

/// The `ssh -W` spawn path with the real `ssh` binary: spawning must
/// succeed (TCP-refused comes later, through the stream) and surface as
/// a clean `ConnectionFailed`, never a hang. Skips when `ssh` is absent.
#[tokio::test]
async fn ssh_w_spawn_path_against_a_closed_port() {
    if Command::new("ssh").arg("-V").output().await.is_err() {
        return println!("Skipping ssh -W spawn test: no ssh binary");
    }
    let jump = ConnectParams {
        host: "127.0.0.1".to_string(),
        port: 9,
        username: "nobody".to_string(),
    };
    // Port 9 on loopback is (almost) always closed: `ssh` exits
    // promptly with "Connection refused" on stderr (nulled here).
    let target = ConnectParams {
        host: "inner.test".to_string(),
        port: 22,
        username: "user".to_string(),
    };
    let auth = HopAuth {
        method: AuthMethod::None,
        creds: CredentialManager::new(vec![]),
        verifier: verifier(),
        responder: None,
        keepalive: Keepalive::default(),
        compression: false,
    };
    let stream = SshWStream::spawn(&jump, &target.host, target.port)
        .await
        .expect("spawning ssh must succeed; the failure comes through the stream");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        connect_inner(stream, &Handshake::start(&target), &target, &auth),
    )
    .await;
    match result {
        Err(_) => panic!("ssh -W to a closed port must fail fast, not hang"),
        Ok(Err(_)) => {}
        Ok(Ok(_)) => panic!("a closed port must not authenticate"),
    }
}

/// What a waiting write reads ahead still reaches the reader, ahead of the end.
#[tokio::test]
async fn a_write_that_waits_keeps_what_it_reads_and_fails_at_the_end() {
    let (mut target, from_target) = tokio::io::duplex(64);
    let (to_target, _unread) = tokio::io::duplex(16);
    let mut stream = FailOnClose::new(tokio::io::join(from_target, to_target));
    target.write_all(b"last words").await.unwrap();
    target.shutdown().await.unwrap();

    // More than the other end takes, and it takes no more.
    let limit = std::time::Duration::from_secs(5);
    let written = tokio::time::timeout(limit, stream.write_all(&[0; 64]))
        .await
        .expect("the write still waits");
    assert_eq!(written.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);

    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).await.unwrap();
    assert_eq!(rest, b"last words");
}
