use super::*;
use std::os::fd::AsFd;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpSocket;
use tokio::time::timeout;

const EVENT_WAIT: Duration = Duration::from_secs(5);
const IO_WAIT: Duration = Duration::from_secs(5);

fn local_rule(bind_port: u16, remote_host: &str, remote_port: u16, enabled: bool) -> ForwardRule {
    ForwardRule {
        kind: ForwardKind::Local,
        bind_addr: "127.0.0.1".to_string(),
        bind_port,
        remote_host: remote_host.to_string(),
        remote_port,
        enabled,
    }
}

fn engine_with(opener: ChannelOpener) -> (ForwardEngine, mpsc::Receiver<ForwardEvent>) {
    let (tx, rx) = mpsc::channel(64);
    (ForwardEngine::with_opener(opener, tx), rx)
}

/// An opener whose "remote" is an in-process echo task over a duplex
/// pair. When `fail_opens` is set, opens fail (refused remote) instead.
fn echo_opener(fail_opens: Arc<AtomicU32>) -> ChannelOpener {
    Arc::new(move |_host: String, _port: u16| {
        let fail_opens = Arc::clone(&fail_opens);
        Box::pin(async move {
            if fail_opens.load(Ordering::SeqCst) > 0 {
                return Err(TransportError::ChannelError("refused".to_string()));
            }
            let (client_end, mut server_end) = tokio::io::duplex(64 * 1024);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                loop {
                    match server_end.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if server_end.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            Ok(Box::pin(client_end) as BoxStream)
        }) as OpenerFuture
    })
}

async fn next_event(rx: &mut mpsc::Receiver<ForwardEvent>) -> ForwardEvent {
    timeout(EVENT_WAIT, rx.recv())
        .await
        .expect("timed out waiting for a forward event")
        .expect("event channel closed")
}

/// A free loopback port (small reuse race, acceptable in tests). The socket
/// never listens: a parallel test's forked child may hold a copy past the
/// drop, which must neither accept nor keep the port from being bound.
async fn free_port() -> u16 {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    socket.local_addr().unwrap().port()
}

async fn write_and_echo(port: u16, payload: &[u8]) -> Vec<u8> {
    let mut sock = timeout(IO_WAIT, TcpStream::connect(("127.0.0.1", port)))
        .await
        .expect("connect timed out")
        .expect("listener refused the connection");
    timeout(IO_WAIT, sock.write_all(payload))
        .await
        .expect("write timed out")
        .expect("write failed");
    let mut out = vec![0u8; payload.len()];
    timeout(IO_WAIT, sock.read_exact(&mut out))
        .await
        .expect("echo timed out")
        .expect("echo read failed");
    out
}

#[tokio::test]
async fn local_forward_copies_both_directions() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    engine.start(vec![local_rule(port, "remote.test", 80, true)]);
    assert_eq!(
        next_event(&mut rx).await,
        ForwardEvent {
            rule_id: 0,
            state: ForwardState::Listening,
        }
    );

    let payload = b"hello-forward";
    assert_eq!(write_and_echo(port, payload).await, payload);

    // The connection lived and died as counted transitions.
    assert_eq!(
        next_event(&mut rx).await,
        ForwardEvent {
            rule_id: 0,
            state: ForwardState::Active { conns: 1 },
        }
    );
    assert_eq!(
        next_event(&mut rx).await,
        ForwardEvent {
            rule_id: 0,
            state: ForwardState::Active { conns: 0 },
        }
    );
    engine.stop();
}

#[tokio::test]
async fn refused_remote_closes_one_conn_and_keeps_listening() {
    let fail_opens = Arc::new(AtomicU32::new(1));
    let (engine, mut rx) = engine_with(echo_opener(Arc::clone(&fail_opens)));
    let port = free_port().await;
    engine.start(vec![local_rule(port, "dead.test", 9, true)]);
    assert!(matches!(
        next_event(&mut rx).await.state,
        ForwardState::Listening
    ));

    // Refused remote: the server closes our socket cleanly (EOF).
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut buf = [0u8; 16];
    let n = timeout(IO_WAIT, sock.read(&mut buf))
        .await
        .expect("close timed out")
        .expect("read failed");
    assert_eq!(n, 0, "refused remote must EOF the accepted socket");
    let event = next_event(&mut rx).await;
    assert!(
        matches!(event.state, ForwardState::LastFailed { .. }),
        "failure must report LastFailed, got: {event:?}"
    );

    // The listener survived: flip the fake to serving and round-trip.
    fail_opens.store(0, Ordering::SeqCst);
    let payload = b"after-refusal";
    assert_eq!(write_and_echo(port, payload).await, payload);
    engine.stop();
}

#[tokio::test]
async fn stop_closes_the_listener() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    engine.start(vec![local_rule(port, "remote.test", 80, true)]);
    assert!(matches!(
        next_event(&mut rx).await.state,
        ForwardState::Listening
    ));

    engine.stop();
    assert_eq!(
        next_event(&mut rx).await,
        ForwardEvent {
            rule_id: 0,
            state: ForwardState::Stopped,
        }
    );
    // Second stop is idempotent: no new events, no panic.
    engine.stop();
    assert!(
        timeout(Duration::from_millis(200), rx.recv())
            .await
            .is_err(),
        "idempotent stop must not re-emit"
    );
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "stopped engine must not listen"
    );
}

#[tokio::test]
async fn set_enabled_toggles_a_rule_live() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    engine.start(vec![local_rule(port, "remote.test", 80, false)]);
    assert_eq!(
        next_event(&mut rx).await,
        ForwardEvent {
            rule_id: 0,
            state: ForwardState::Stopped,
        }
    );
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "disabled rule must not listen"
    );

    engine.set_enabled(0, true);
    assert!(matches!(
        next_event(&mut rx).await.state,
        ForwardState::Listening
    ));
    let payload = b"live-toggle";
    assert_eq!(write_and_echo(port, payload).await, payload);
    // Drain the Active transitions so later assertions see fresh events.
    assert!(matches!(
        next_event(&mut rx).await.state,
        ForwardState::Active { .. }
    ));
    assert!(matches!(
        next_event(&mut rx).await.state,
        ForwardState::Active { .. }
    ));

    engine.set_enabled(0, false);
    assert_eq!(
        next_event(&mut rx).await,
        ForwardEvent {
            rule_id: 0,
            state: ForwardState::Stopped,
        }
    );
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "disabling must close the listener"
    );

    // Unknown ids are ignored, never a panic.
    engine.set_enabled(99, true);
    engine.stop();
}

/// A reconnect binds the same ports right after `stop`, so they must be
/// free by the time it returns. Nothing here awaits between the two: on
/// this current-thread runtime an aborted task has not run yet. The copy of
/// the socket stands in for one a forked child holds until it execs.
#[tokio::test]
async fn stopping_a_rule_frees_its_port_before_returning() {
    let stops: [fn(&ForwardEngine); 2] = [
        |engine| engine.stop(),
        |engine| engine.set_enabled(0, false),
    ];
    for stop in stops {
        let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
        let port = free_port().await;
        engine.start(vec![local_rule(port, "remote.test", 80, true)]);
        assert_eq!(next_event(&mut rx).await.state, ForwardState::Listening);

        let copy = match &*lock(&lock(&engine.inner.tasks)[&0].socket) {
            Socket::Open(listener) => listener.as_fd().try_clone_to_owned().unwrap(),
            _ => panic!("a listening rule has an open socket"),
        };
        stop(&engine);
        assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
        let rebound = std::net::TcpListener::bind(("127.0.0.1", port));
        assert!(rebound.is_ok(), "{:?}", rebound.err());
        assert_eq!(next_event(&mut rx).await.state, ForwardState::Stopped);
        drop(copy);
    }
}

/// A stop that beats the bind leaves nothing listening.
#[tokio::test]
async fn a_rule_stopped_before_its_bind_never_binds() {
    let addr = SocketAddr::from(([127, 0, 0, 1], free_port().await));
    let mut socket = Socket::Binding;
    socket.close();
    assert!(!socket.open(&[addr]).unwrap());
    assert!(matches!(socket, Socket::Closed));
}

/// A connection accepted just before a stop is aborted, not left running or
/// handed to the rule's next run.
#[tokio::test]
async fn a_connection_that_outlived_its_rule_is_aborted() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    engine.start(vec![local_rule(port, "remote.test", 80, true)]);
    assert_eq!(next_event(&mut rx).await.state, ForwardState::Listening);
    let old = Arc::clone(&lock(&engine.inner.tasks)[&0].socket);

    for enabled in [false, true] {
        engine.set_enabled(0, enabled);
        let conn = tokio::spawn(std::future::pending::<()>());
        let handle = conn.abort_handle();
        engine.inner.track(0, &old, conn);
        timeout(EVENT_WAIT, async {
            while !handle.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the connection was not aborted");
    }
    assert!(lock(&engine.inner.tasks)[&0].conns.is_empty());
    engine.stop();
}

#[tokio::test]
async fn remote_and_dynamic_kinds_are_skipped() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    let skipped = |kind| ForwardRule {
        kind,
        ..local_rule(port, "remote.test", 80, true)
    };
    engine.start(vec![
        skipped(ForwardKind::Remote),
        skipped(ForwardKind::Dynamic),
    ]);
    for id in 0..2 {
        assert_eq!(
            next_event(&mut rx).await,
            ForwardEvent {
                rule_id: id,
                state: ForwardState::Stopped,
            }
        );
    }
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "v2 kinds must bind nothing"
    );
    engine.stop();
}

#[tokio::test]
async fn bind_failure_reports_last_failed() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let squat = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = squat.local_addr().unwrap().port();
    engine.start(vec![local_rule(port, "remote.test", 80, true)]);
    let event = next_event(&mut rx).await;
    assert!(
        matches!(event.state, ForwardState::LastFailed { .. }),
        "taken port must report LastFailed, got: {event:?}"
    );
    engine.stop();
}

#[tokio::test]
async fn a_bind_failure_is_logged() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let squat = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = squat.local_addr().unwrap().port();
    // The runtime is current-thread: the listener task logs on this one.
    let (buffer, guard) = crate::logging::tests::capture(None);
    engine.start(vec![local_rule(port, "remote.test", 80, true)]);
    let event = next_event(&mut rx).await;
    drop(guard);
    assert!(
        matches!(event.state, ForwardState::LastFailed { .. }),
        "taken port must report LastFailed, got: {event:?}"
    );

    let output = buffer.contents();
    let line = output
        .lines()
        .find(|line| line.contains("forward failed to bind"))
        .unwrap_or_else(|| panic!("no bind failure line in:\n{output}"));
    assert!(line.contains("WARN"), "{line}");
    assert!(line.contains("rule=0"), "{line}");
    assert!(line.contains(&format!("bind_port={port}")), "{line}");
    assert!(!output.contains("forward listening"), "{output}");
    engine.stop();
}

#[tokio::test]
async fn empty_bind_addr_means_loopback() {
    let (engine, mut rx) = engine_with(echo_opener(Arc::new(AtomicU32::new(0))));
    let port = free_port().await;
    let rule = ForwardRule {
        bind_addr: "   ".to_string(),
        ..local_rule(port, "remote.test", 80, true)
    };
    engine.start(vec![rule]);
    assert!(matches!(
        next_event(&mut rx).await.state,
        ForwardState::Listening
    ));
    let payload = b"loopback-bind";
    assert_eq!(write_and_echo(port, payload).await, payload);
    engine.stop();
}
