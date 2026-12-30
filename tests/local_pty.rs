//! `LocalTransport` against a real `forkpty` and `/bin/bash` or `/bin/sh`
//! (doc 06 §Local shell): a local shell runs commands.

use std::path::Path;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::timeout;

use wayterm::store::model::{SessionConfig, SessionType};
use wayterm::transport::local::LocalTransport;
use wayterm::transport::types::{Transport, TransportEvent, TransportState};

const WAIT: Duration = Duration::from_secs(10);
/// How soon a shell's exit must be reported.
const END_WAIT: Duration = Duration::from_secs(5);

/// A transport running `shell`, its events on a channel of `capacity`.
fn shell_on(shell: &str, capacity: usize) -> (LocalTransport, mpsc::Receiver<TransportEvent>) {
    let config = SessionConfig {
        session_type: SessionType::LocalShell,
        local_shell: Some(shell.into()),
        ..SessionConfig::default()
    };
    let (tx, rx) = mpsc::channel(capacity);
    (LocalTransport::new(&config, tx, 24, 80), rx)
}

fn bash() -> (LocalTransport, mpsc::Receiver<TransportEvent>) {
    shell_on("/bin/bash", 256)
}

/// The output up to `SessionEnded`.
async fn output_until_ended(rx: &mut mpsc::Receiver<TransportEvent>) -> String {
    let mut seen = String::new();
    let ended = timeout(END_WAIT, async {
        loop {
            match rx.recv().await {
                Some(TransportEvent::DataReceived(data)) => {
                    seen.push_str(&String::from_utf8_lossy(&data))
                }
                Some(TransportEvent::SessionEnded) => break,
                Some(TransportEvent::ConnectionLost) => panic!("exit reported as ConnectionLost"),
                Some(_) => {}
                None => panic!("event channel closed before SessionEnded"),
            }
        }
    })
    .await;
    let tail: String = seen
        .chars()
        .skip(seen.chars().count().saturating_sub(300))
        .collect();
    assert!(ended.is_ok(), "no SessionEnded; output ends: {tail:?}");
    seen
}

/// The pid the shell printed as `<name>=<pid>.`.
fn printed_pid(seen: &str, name: &str) -> libc::pid_t {
    marked(seen, &format!("{name}="), ".")
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no {name} in {seen:?}"))
}

/// The shell `pid` is no longer our child: it was waited for.
fn assert_reaped(pid: libc::pid_t) {
    let mut status = 0;
    // SAFETY: a non-blocking waitpid with a valid status pointer.
    let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
    let errno = std::io::Error::last_os_error().raw_os_error();
    assert_eq!(
        (r, errno),
        (-1, Some(libc::ECHILD)),
        "child {pid} not reaped"
    );
}

/// Wait until the process whose pid is written to `pid_file` has exited and
/// is still waiting to be reaped.
async fn wait_until_zombie(pid_file: &Path) {
    let exited = timeout(WAIT, async {
        loop {
            let state = std::fs::read_to_string(pid_file)
                .ok()
                .and_then(|pid| std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())).ok());
            // `pid (comm) state …`
            if state.is_some_and(|s| s.rsplit(')').next().is_some_and(|r| r.starts_with(" Z"))) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(exited.is_ok(), "the shell did not exit");
}

/// Accumulate output until `matches` accepts it; returns the output.
async fn output_until(
    rx: &mut mpsc::Receiver<TransportEvent>,
    mut matches: impl FnMut(&str) -> bool,
) -> String {
    let mut seen = String::new();
    let found = timeout(WAIT, async {
        while !matches(&seen) {
            match rx.recv().await {
                Some(TransportEvent::DataReceived(data)) => {
                    seen.push_str(&String::from_utf8_lossy(&data))
                }
                Some(_) => {}
                None => panic!("event channel closed; output so far: {seen:?}"),
            }
        }
    })
    .await;
    assert!(found.is_ok(), "timed out; output so far: {seen:?}");
    seen
}

/// The first value the shell printed between `start` and `end`. The echoed
/// command line holds the same markers around an unexpanded `$…`, so any
/// value containing `$` is skipped.
fn marked<'a>(seen: &'a str, start: &str, end: &str) -> Option<&'a str> {
    seen.match_indices(start).find_map(|(i, _)| {
        let rest = &seen[i + start.len()..];
        let value = &rest[..rest.find(end)?];
        (!value.contains('$')).then_some(value)
    })
}

#[tokio::test]
async fn echo_output_arrives_as_data_received() {
    let (mut t, mut rx) = bash();
    t.connect().await.expect("connect");
    assert_eq!(t.state(), TransportState::Connected);
    assert_eq!(t.description(), "/bin/bash");

    // Quoted apart so the echoed command line cannot satisfy the match.
    t.write(b"echo wayterm-'p5'-local\n").await.expect("write");
    output_until(&mut rx, |s| s.contains("wayterm-p5-local")).await;
    t.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn resize_reaches_the_child() {
    let (mut t, mut rx) = bash();
    t.connect().await.expect("connect");
    t.resize(37, 113).await.expect("resize");

    t.write(b"echo \"size=$(stty size).\"\n")
        .await
        .expect("write");
    let seen = output_until(&mut rx, |s| marked(s, "size=", ".").is_some()).await;
    assert_eq!(
        marked(&seen, "size=", "."),
        Some("37 113"),
        "output: {seen:?}"
    );
    t.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn exit_reports_session_ended_and_reaps_the_child() {
    let (mut t, mut rx) = bash();
    t.connect().await.expect("connect");

    t.write(b"echo \"pid=$$.\"\n").await.expect("write");
    let seen = output_until(&mut rx, |s| marked(s, "pid=", ".").is_some()).await;
    let pid: libc::pid_t = marked(&seen, "pid=", ".")
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no pid in {seen:?}"));

    t.write(b"exit\n").await.expect("write exit");
    let ended = timeout(WAIT, async {
        loop {
            match rx.recv().await {
                Some(TransportEvent::SessionEnded) => break,
                // A shell that exits is not a dropped connection.
                Some(TransportEvent::ConnectionLost) => panic!("exit reported as ConnectionLost"),
                Some(_) => {}
                None => panic!("event channel closed before SessionEnded"),
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "no SessionEnded after exit");

    // The reader reaps before reporting: the pid is no longer our child.
    let mut status = 0;
    // SAFETY: a non-blocking waitpid with a valid status pointer.
    let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
    let errno = std::io::Error::last_os_error().raw_os_error();
    assert_eq!(
        (r, errno),
        (-1, Some(libc::ECHILD)),
        "child {pid} not reaped"
    );

    let state = timeout(WAIT, async {
        while t.state() != TransportState::Disconnected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(state.is_ok(), "state stayed {:?}", t.state());
    t.disconnect().await.expect("disconnect after exit");
}

#[tokio::test]
async fn an_ended_transport_connects_again() {
    let (mut t, mut rx) = shell_on("/bin/sh", 256);
    t.connect().await.expect("connect");
    t.write(b"exit\n").await.expect("write exit");
    output_until_ended(&mut rx).await;

    t.connect().await.expect("connect again");
    assert_eq!(t.state(), TransportState::Connected);
    t.write(b"echo second-'shell'\n").await.expect("write");
    output_until(&mut rx, |s| s.contains("second-shell")).await;
    t.disconnect().await.expect("disconnect");
}

/// The terminal sends UTF-8, and the line discipline has to be told, or a
/// Backspace in canonical mode erases one byte of a character.
#[tokio::test]
async fn the_pty_takes_its_input_as_utf8() {
    let (mut t, mut rx) = shell_on("/bin/sh", 256);
    t.connect().await.expect("connect");

    t.write(b"stty -a; echo end-'of'-settings\n")
        .await
        .expect("write");
    let seen = output_until(&mut rx, |s| s.contains("end-of-settings")).await;
    assert!(
        seen.split_whitespace().any(|word| word == "iutf8"),
        "output: {seen:?}"
    );
    t.disconnect().await.expect("disconnect");
}

/// A job left on the PTY keeps the slave open, so the master never reports
/// `EIO`: the shell's own exit ends the session.
#[tokio::test]
async fn exit_past_a_background_job_reports_session_ended() {
    let (mut t, mut rx) = shell_on("/bin/sh", 256);
    t.connect().await.expect("connect");

    // The job ignores the hang-up, as one under `nohup` does.
    t.write(b"(trap '' HUP; exec sleep 30) & echo \"job=$!. pid=$$.\"; exit\n")
        .await
        .expect("write");
    let seen = output_until_ended(&mut rx).await;
    let job = printed_pid(&seen, "job");

    assert_eq!(t.state(), TransportState::Disconnected);
    assert_reaped(printed_pid(&seen, "pid"));
    t.disconnect().await.expect("disconnect after exit");
    // SAFETY: signalling the job this test started.
    unsafe { libc::kill(job, libc::SIGKILL) };
}

/// What the shell wrote just before it exited arrives before the end is
/// reported, also when none of it has been read yet.
#[tokio::test]
async fn output_an_exited_shell_left_arrives_before_session_ended() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("pid");
    // One event's room and nobody reading: the reader stalls, and the
    // output stays queued on the PTY.
    let (mut t, mut rx) = shell_on("/bin/sh", 1);
    t.connect().await.expect("connect");
    let command = format!(
        "(trap '' HUP; exec sleep 30) & echo \"job=$!.\"; seq 2000; echo $$ > '{}'; exit\n",
        pid_file.display()
    );
    t.write(command.as_bytes()).await.expect("write");
    wait_until_zombie(&pid_file).await;
    // Long past the moment the exit can be noticed, so that it is noticed
    // before the queued output is read.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let seen = output_until_ended(&mut rx).await;
    let job = printed_pid(&seen, "job");
    let numbers: Vec<u32> = seen.lines().filter_map(|l| l.parse().ok()).collect();
    assert_eq!(numbers, (1..=2000).collect::<Vec<u32>>());
    t.disconnect().await.expect("disconnect after exit");
    // SAFETY: signalling the job this test started.
    unsafe { libc::kill(job, libc::SIGKILL) };
}

/// A job that never stops writing does not delay the end.
#[tokio::test]
async fn a_job_that_keeps_writing_does_not_delay_session_ended() {
    let (mut t, mut rx) = shell_on("/bin/sh", 4);
    t.connect().await.expect("connect");

    t.write(b"(trap '' HUP; exec yes) & exit\n")
        .await
        .expect("write");
    // Read slower than the job writes, so the PTY never runs dry.
    let ended = timeout(END_WAIT, async {
        loop {
            match rx.recv().await {
                Some(TransportEvent::SessionEnded) => break,
                Some(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                None => panic!("event channel closed before SessionEnded"),
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "no SessionEnded");
    // Hanging up the PTY ends the job: its next write fails.
    t.disconnect().await.expect("disconnect after exit");
}
