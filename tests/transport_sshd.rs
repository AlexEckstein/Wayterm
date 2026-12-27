//! The SSH transport, auth chain, and SFTP task against a real sshd (see
//! `common` for the environment; CI runs this suite).

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use common::*;
use russh::ChannelMsg;
use russh::keys::ssh_key::LineEnding;
use wayterm::sftp::{SftpClient, SftpCommand, ShellCwdProbe, commands::DirEntry};
use wayterm::store::model::SessionConfig;
use wayterm::transport::auth::{AuthConfig, AuthMethodKind, AuthOutcome, authenticate_chain};
use wayterm::transport::connection::{AuthMethod, SshConnection};
use wayterm::transport::credentials::CredentialManager;
use wayterm::transport::host_stats::{self, Sample, Wanted};
use wayterm::transport::key_install::{Installed, install, verify};
use wayterm::transport::ssh::SSHTransport;
use wayterm::transport::types::{Transport, TransportError, TransportEvent, TransportState};

fn ssh_transport(connection: Arc<SshConnection>) -> (SSHTransport, mpsc::Receiver<TransportEvent>) {
    let (tx, rx) = mpsc::channel(64);
    (SSHTransport::new(connection, tx, 24, 80), rx)
}

#[tokio::test]
async fn password_auth_exec_echo() {
    let Some(f) = fixture() else { return };

    let connection = connect_password(&f).await;
    let (mut transport, mut rx) = ssh_transport(connection);

    transport.connect().await.expect("connect failed");
    let cmd = b"echo 'wayterm-password-echo'\n";
    transport.write(cmd).await.expect("write failed");

    collect_echo(&mut rx, "wayterm-password-echo").await;
    transport.disconnect().await.expect("disconnect failed");
}

#[tokio::test]
async fn key_auth_exec_echo() {
    let Some(f) = fixture() else { return };

    let Some(key_path) = f.key_path.clone() else {
        return println!("Skipping key auth: SSH_TEST_KEY_PATH is not set");
    };
    let connection = connect_with(
        &f,
        AuthMethod::Key {
            path: key_path,
            passphrase: None,
        },
        CredentialManager::new(vec![]),
        password_responder(&f.password),
    )
    .await;
    let (mut transport, mut rx) = ssh_transport(connection);

    transport.connect().await.expect("connect failed");
    let cmd = b"echo 'wayterm-key-echo'\n";
    transport.write(cmd).await.expect("write failed");

    collect_echo(&mut rx, "wayterm-key-echo").await;
    transport.disconnect().await.expect("disconnect failed");
}

#[tokio::test]
async fn resize_propagation_reaches_remote_pty() {
    let Some(f) = fixture() else { return };

    let connection = connect_password(&f).await;
    let (mut transport, mut rx) = ssh_transport(connection);

    transport.connect().await.expect("connect failed");
    // Resize to a distinctive size and query it via stty.
    transport.resize(42, 137).await.expect("resize failed");

    let cmd = b"stty size\n";
    transport.write(cmd).await.expect("write failed");

    collect_echo(&mut rx, "42 137").await;
    transport.disconnect().await.expect("disconnect failed");
}

#[tokio::test]
async fn disconnect_is_idempotent() {
    let Some(f) = fixture() else { return };

    let connection = connect_password(&f).await;
    let (mut transport, _rx) = ssh_transport(connection);

    transport.connect().await.expect("connect failed");
    transport.disconnect().await.expect("disconnect failed");
    transport
        .disconnect()
        .await
        .expect("second disconnect failed");
    assert_eq!(transport.state(), TransportState::Disconnected);
}

#[tokio::test]
async fn reader_pushes_data_received_events() {
    let Some(f) = fixture() else { return };

    let connection = connect_password(&f).await;
    let (mut transport, mut rx) = ssh_transport(connection);

    transport.connect().await.expect("connect failed");
    transport
        .write(b"echo 'data-event-marker'\n")
        .await
        .expect("write failed");

    let saw_data = timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Some(TransportEvent::DataReceived(bytes)) => {
                    if String::from_utf8_lossy(&bytes).contains("data-event-marker") {
                        return true;
                    }
                }
                Some(TransportEvent::ConnectionLost) => return false,
                Some(_) => {}
                None => return false,
            }
        }
    })
    .await
    .unwrap_or(false);

    assert!(saw_data, "reader task must push DataReceived events");
    transport.disconnect().await.expect("disconnect failed");
}

#[tokio::test]
async fn exit_ends_the_session_without_losing_the_connection() {
    let Some(f) = fixture() else { return };

    let connection = connect_password(&f).await;
    let (mut transport, mut rx) = ssh_transport(connection.clone());

    transport.connect().await.expect("connect failed");
    transport.write(b"exit\n").await.expect("write failed");

    // EOF arrives before the exit status: the reader must wait for the close.
    let ended = timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Some(TransportEvent::SessionEnded) => return true,
                Some(TransportEvent::ConnectionLost) | None => return false,
                Some(_) => {}
            }
        }
    })
    .await
    .unwrap_or(false);

    assert!(
        ended,
        "a shell exiting must report SessionEnded, not ConnectionLost"
    );
    // Only the channel closed; the shared connection still opens channels.
    assert!(connection.open_session_channel().await.is_ok());
    transport.disconnect().await.expect("disconnect failed");
}

#[tokio::test]
async fn keyboard_interactive_auth_exec_echo() {
    let Some(f) = fixture() else { return };

    let connection = connect_with(
        &f,
        AuthMethod::KeyboardInteractive,
        CredentialManager::new(vec![]),
        answer_all(&f.password),
    )
    .await;
    let (mut transport, mut rx) = ssh_transport(connection);

    transport.connect().await.expect("connect failed");
    let cmd = b"echo 'wayterm-kbd-interactive-echo'\n";
    transport.write(cmd).await.expect("write failed");

    collect_echo(&mut rx, "wayterm-kbd-interactive-echo").await;
    transport.disconnect().await.expect("disconnect failed");
}

#[tokio::test]
async fn auth_failure_returns_failed_with_methods_remaining() {
    let Some(f) = fixture() else { return };

    let mut handle = connect_raw(&f).await;
    let creds = password_creds("definitely-wrong-password");
    let config = AuthConfig {
        credentials: &creds,
        key_path: None,
        key_passphrase: None,
        try_agent: false,
        try_password: true,
        try_keyboard_interactive: false,
        challenge_responder: None,
    };

    let outcome = authenticate_chain(&mut handle, &f.user, &config)
        .await
        .expect("auth chain should run to completion");

    match outcome {
        AuthOutcome::Failed {
            reason,
            methods_remaining,
        } => {
            assert!(
                reason.to_ascii_lowercase().contains("password")
                    || reason.to_ascii_lowercase().contains("keyboard-interactive"),
                "failure reason should mention an auth method: {reason}"
            );
            assert!(
                methods_remaining.contains(&AuthMethodKind::KeyboardInteractive)
                    || methods_remaining.contains(&AuthMethodKind::Agent),
                "expected at least one untried method in remaining list: {:?}",
                methods_remaining
            );
        }
        other => panic!("expected AuthOutcome::Failed, got {other:?}"),
    }
}

// ---- SFTP (doc 07) ----

#[tokio::test]
async fn sftp_list_dir_returns_seeded_home() {
    let Some(f) = fixture() else { return };

    let connection = connect_password(&f).await;
    let client = SftpClient::new(connection.clone());

    let entries: Vec<DirEntry> = sftp_cmd(&client, |reply| SftpCommand::Cd {
        path: format!("/home/{}", f.user),
        reply,
    })
    .await
    .expect("cd into home failed");

    assert!(!entries.is_empty(), "home listing must not be empty");
    assert!(
        entries.iter().any(|e| e.name == ".ssh" && e.is_dir),
        "seeded .ssh directory must be listed"
    );
    for pair in entries.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if a.is_dir != b.is_dir {
            assert!(a.is_dir, "directories must sort before files");
        } else {
            let (la, lb) = (a.name.to_ascii_lowercase(), b.name.to_ascii_lowercase());
            assert!(
                la <= lb,
                "entries of the same kind must sort case-insensitively"
            );
        }
    }

    drop(client);
    connection.disconnect().await.expect("disconnect failed");
}

/// Browsing starts at `.` and goes up from there by `..` steps (doc 07
/// §Commands): the server resolves both against the home directory.
#[tokio::test]
async fn sftp_lists_above_the_home_by_dot_steps() {
    let Some(f) = fixture() else { return };

    let connection = connect_any(&f).await;
    let client = SftpClient::new(connection.clone());
    let list = |path: &str| {
        let path = path.to_string();
        sftp_cmd(&client, |reply| SftpCommand::Cd { path, reply })
    };

    let home = list(".").await.expect("listing the home failed");
    assert!(home.iter().any(|e| e.name == ".ssh" && e.is_dir));
    let above = list("..").await.expect("listing above the home failed");
    assert!(
        above.iter().any(|e| e.name == f.user && e.is_dir),
        "`..` is not the directory holding the home"
    );
    let back = list(&format!("../{}", f.user)).await;
    assert_eq!(back.expect("listing back down failed"), home);

    drop(client);
    connection.disconnect().await.expect("disconnect failed");
}

#[tokio::test]
async fn sftp_upload_download_round_trip_reports_progress() {
    let Some(f) = fixture() else { return };

    let connection = connect_password(&f).await;
    let client = SftpClient::new(connection.clone());
    let tag = unique_tag();

    let size = 100 * 1024u64;
    let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();

    let directory = tempfile::tempdir().expect("create tempdir");
    let local_upload = directory.path().join("upload.bin");
    let local_download = directory.path().join("download.bin");
    std::fs::write(&local_upload, &payload).expect("seed upload file");

    // Upload a 100 KiB payload and watch cumulative progress.
    let (reply_tx, reply_rx) = oneshot::channel();
    let (progress_tx, mut progress_rx) = mpsc::channel(32);
    let up_id = client.next_transfer_id();
    let remote_upload = format!("/home/{}/wayterm-sftp-up-{tag}.bin", f.user);
    client
        .request(SftpCommand::Upload {
            transfer_id: up_id,
            local_path: local_upload.to_string_lossy().into_owned(),
            remote_path: remote_upload.clone(),
            progress: progress_tx,
            reply: reply_tx,
        })
        .await
        .expect("sftp task queue closed");
    let up_reply: Result<u64, String> = timeout(Duration::from_secs(60), reply_rx)
        .await
        .expect("upload timed out")
        .expect("upload task ended before replying");
    let mut up_events = Vec::new();
    while let Ok(Some(event)) = timeout(Duration::from_secs(5), progress_rx.recv()).await {
        up_events.push(event);
    }
    assert_eq!(up_reply.expect("upload failed"), size);
    let last = up_events.last().expect("upload must report progress");
    assert_eq!((last.transferred, last.total), (size, size));

    // Download it back and check byte-for-byte equality.
    let (reply_tx, reply_rx) = oneshot::channel();
    let (progress_tx, mut progress_rx) = mpsc::channel(32);
    let dl_id = client.next_transfer_id();
    client
        .request(SftpCommand::Download {
            transfer_id: dl_id,
            remote_path: remote_upload.clone(),
            local_path: local_download.to_string_lossy().into_owned(),
            progress: progress_tx,
            reply: reply_tx,
        })
        .await
        .expect("sftp task queue closed");
    let dl_reply: Result<u64, String> = timeout(Duration::from_secs(60), reply_rx)
        .await
        .expect("download timed out")
        .expect("download task ended before replying");
    let mut dl_events = Vec::new();
    while let Ok(Some(event)) = timeout(Duration::from_secs(5), progress_rx.recv()).await {
        dl_events.push(event);
    }
    assert_eq!(dl_reply.expect("download failed"), size);
    let last = dl_events.last().expect("download must report progress");
    assert_eq!((last.transferred, last.total), (size, size));

    let downloaded = std::fs::read(&local_download).expect("read downloaded file");
    assert_eq!(
        downloaded, payload,
        "downloaded bytes must match uploaded bytes"
    );

    // Cancelling a finished transfer is a harmless no-op.
    client
        .request(SftpCommand::Cancel { transfer_id: dl_id })
        .await
        .expect("sftp task queue closed");

    sftp_cmd(&client, |reply| SftpCommand::Delete {
        path: remote_upload.clone(),
        reply,
    })
    .await
    .expect("cleanup delete failed");
    drop(client);
    connection.disconnect().await.expect("disconnect failed");
}

/// `authorized_keys` is the file the fixture is sure to have as `0600`.
#[tokio::test]
async fn sftp_download_of_a_private_file_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let Some(f) = fixture() else { return };

    let connection = connect_any(&f).await;
    let client = SftpClient::new(connection.clone());
    let directory = tempfile::tempdir().expect("create tempdir");
    let local = directory.path().join("private");
    let (progress, _samples) = mpsc::channel(4);
    let downloaded: Result<u64, String> = sftp_cmd(&client, |reply| SftpCommand::Download {
        transfer_id: client.next_transfer_id(),
        remote_path: format!("/home/{}/.ssh/authorized_keys", f.user),
        local_path: local.to_string_lossy().into_owned(),
        progress,
        reply,
    })
    .await;

    downloaded.expect("download failed");
    let mode = std::fs::metadata(&local).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    drop(client);
    connection.disconnect().await.expect("disconnect failed");
}

#[tokio::test]
async fn sftp_mkdir_rename_delete_round_trip() {
    let Some(f) = fixture() else { return };

    let connection = connect_password(&f).await;
    let client = SftpClient::new(connection.clone());
    let tag = unique_tag();
    let base = format!("/home/{}", f.user);
    let dir_a = format!("{base}/wayterm-dir-{tag}");
    let dir_b = format!("{base}/wayterm-dir-renamed-{tag}");

    sftp_cmd(&client, |reply| SftpCommand::Mkdir {
        path: dir_a.clone(),
        reply,
    })
    .await
    .expect("mkdir failed");

    sftp_cmd(&client, |reply| SftpCommand::Rename {
        from: dir_a.clone(),
        to: dir_b.clone(),
        reply,
    })
    .await
    .expect("rename failed");

    let entries: Vec<DirEntry> = sftp_cmd(&client, |reply| SftpCommand::Cd {
        path: base.clone(),
        reply,
    })
    .await
    .expect("list home failed");
    assert!(
        entries
            .iter()
            .any(|e| e.name == format!("wayterm-dir-renamed-{tag}")),
        "renamed directory must be visible"
    );
    assert!(
        !entries
            .iter()
            .any(|e| e.name == format!("wayterm-dir-{tag}")),
        "old name must no longer exist after rename"
    );

    sftp_cmd(&client, |reply| SftpCommand::Delete {
        path: dir_b.clone(),
        reply,
    })
    .await
    .expect("delete directory failed");

    let entries: Vec<DirEntry> = sftp_cmd(&client, |reply| SftpCommand::Cd { path: base, reply })
        .await
        .expect("list home failed");
    assert!(
        !entries
            .iter()
            .any(|e| e.name == format!("wayterm-dir-renamed-{tag}")),
        "deleted directory must be gone"
    );

    // Deleting a path that no longer exists must error, not hang.
    assert!(
        sftp_cmd(&client, |reply| SftpCommand::Delete { path: dir_b, reply })
            .await
            .is_err(),
        "deleting a missing path should error"
    );

    drop(client);
    connection.disconnect().await.expect("disconnect failed");
}

#[tokio::test]
async fn sftp_command_errors_after_connection_disconnect() {
    let Some(f) = fixture() else { return };

    let connection = connect_password(&f).await;
    let client = SftpClient::new(connection.clone());

    let _baseline: Vec<DirEntry> = sftp_cmd(&client, |reply| SftpCommand::Cd {
        path: format!("/home/{}", f.user),
        reply,
    })
    .await
    .expect("baseline listing should succeed");

    connection.disconnect().await.expect("disconnect failed");

    let after: Result<Vec<DirEntry>, String> = sftp_cmd(&client, |reply| SftpCommand::Cd {
        path: "/".into(),
        reply,
    })
    .await;
    assert!(
        after.is_err(),
        "a command on the dead session must surface an error"
    );

    let reopened: Result<Vec<DirEntry>, String> = sftp_cmd(&client, |reply| SftpCommand::Cd {
        path: "/".into(),
        reply,
    })
    .await;
    assert!(
        reopened.is_err(),
        "a reattempt (fresh session attempt) must also error"
    );

    drop(client);
}

/// A folder is no upload: it is refused before the server is asked to
/// create, or empty, a file of its name.
#[tokio::test]
async fn sftp_upload_refuses_a_directory_and_creates_nothing() {
    let Some(f) = fixture() else { return };

    let connection = connect_any(&f).await;
    let client = SftpClient::new(connection.clone());
    let folder = tempfile::tempdir().expect("create tempdir");
    let remote = format!("/home/{}/wayterm-sftp-dir-{}", f.user, unique_tag());

    let (progress, _samples) = mpsc::channel(4);
    let uploaded: Result<u64, String> = sftp_cmd(&client, |reply| SftpCommand::Upload {
        transfer_id: client.next_transfer_id(),
        local_path: folder.path().to_string_lossy().into_owned(),
        remote_path: remote.clone(),
        progress,
        reply,
    })
    .await;
    // Removes what a wrongly started upload left, too.
    let left = sftp_cmd(&client, |reply| SftpCommand::Delete {
        path: remote.clone(),
        reply,
    })
    .await;

    let err = uploaded.expect_err("a directory was uploaded");
    assert!(err.ends_with("is not a regular file"), "got: {err}");
    assert!(left.is_err(), "the refused upload made a remote file");

    drop(client);
    connection.disconnect().await.expect("disconnect failed");
}

// ---- Following the shell (doc 07) ----

/// Key auth when the fixture has a key, so the probe tests also run
/// against a password-less local sshd.
async fn connect_any(f: &Fixture) -> Arc<SshConnection> {
    match f.key_path.clone() {
        Some(path) => {
            connect_with(
                f,
                AuthMethod::Key {
                    path,
                    passphrase: None,
                },
                CredentialManager::new(vec![]),
                password_responder(&f.password),
            )
            .await
        }
        None => connect_password(f).await,
    }
}

/// A shell on `connection`, past its first command.
async fn started_shell(
    connection: &Arc<SshConnection>,
    command: &str,
) -> (SSHTransport, mpsc::Receiver<TransportEvent>) {
    let (mut shell, mut rx) = ssh_transport(Arc::clone(connection));
    shell.connect().await.expect("connect failed");
    // The echo shows `ran-%s`; only the output says `ran-it`.
    let line = format!("{command}; printf 'ran-%s\\n' it\n");
    shell.write(line.as_bytes()).await.expect("write failed");
    collect_echo(&mut rx, "ran-it").await;
    (shell, rx)
}

#[tokio::test]
async fn shell_cwd_probe_finds_the_shells_directory() {
    let Some(f) = fixture() else { return };
    let connection = connect_any(&f).await;
    let probe = ShellCwdProbe::new(&connection, None);

    let (mut shell, _rx) = started_shell(&connection, "cd /tmp").await;
    assert_eq!(probe.run().await.as_deref(), Some("/tmp"));

    let (mut second, _rx2) = started_shell(&connection, "cd /").await;
    assert_eq!(
        probe.run().await,
        None,
        "two shells on one connection cannot be told apart"
    );

    second.disconnect().await.expect("disconnect failed");
    shell.disconnect().await.expect("disconnect failed");
}

#[tokio::test]
async fn shell_cwd_probe_gives_up_on_a_missing_tmux_session() {
    let Some(f) = fixture() else { return };
    let connection = connect_any(&f).await;
    let probe = ShellCwdProbe::new(&connection, Some("wayterm-no-such-session".into()));
    assert_eq!(probe.run().await, None);
}

/// A host's figures from its script: the first uptime, CPU, memory and
/// counters, and every disk reading.
#[derive(Debug, Default)]
struct Figures {
    uptime: Option<u64>,
    cpu: Option<wayterm::transport::load::CpuSample>,
    memory: Option<wayterm::transport::load::Memory>,
    net: Option<wayterm::transport::bandwidth::Counters>,
    disks: Vec<wayterm::transport::disks::Disks>,
}

impl Figures {
    /// Every figure, and both `df` jobs of the first round.
    fn complete(&self) -> bool {
        self.uptime.is_some()
            && self.cpu.is_some()
            && self.memory.is_some()
            && self.net.is_some()
            && self.disks.len() >= 2
    }

    fn mounts(&self) -> Vec<String> {
        let last = self.disks.last().expect("a disk reading");
        last.filesystems.iter().map(|f| f.mount.clone()).collect()
    }
}

/// What `received` gives until every figure came or `within` passed.
async fn gather(received: &mut mpsc::Receiver<Sample>, within: Duration) -> Figures {
    let mut figures = Figures::default();
    let _ = timeout(within, async {
        while !figures.complete() {
            match received.recv().await.expect("the stream stays open") {
                Sample::Uptime(secs) => figures.uptime = figures.uptime.or(Some(secs)),
                Sample::Cpu(cpu) => figures.cpu = figures.cpu.take().or(Some(cpu)),
                Sample::Memory(memory) => figures.memory = figures.memory.or(Some(memory)),
                Sample::Net(net) => figures.net = figures.net.take().or(Some(net)),
                Sample::Disks(disks) => figures.disks.push(disks),
            }
        }
    })
    .await;
    figures
}

/// The CI sshd runs on this machine, so the one channel's figures are the
/// ones the same script reads locally.
#[tokio::test]
async fn the_server_streams_every_figure_on_one_channel() {
    let Some(f) = fixture() else { return };
    let (samples, mut local) = mpsc::channel(8);
    let started = Instant::now();
    let local_stream = tokio::spawn(host_stats::stream_local(Wanted::ALL, samples));
    let expected = gather(&mut local, Duration::from_secs(10)).await;
    drop(local);
    timeout(Duration::from_secs(10), local_stream)
        .await
        .expect("dropping the receiver ends the local script")
        .unwrap();

    let connection = connect_any(&f).await;
    let (samples, mut received) = mpsc::channel(8);
    let stream = tokio::spawn(host_stats::stream_server(
        Arc::downgrade(&connection),
        Wanted::ALL,
        samples,
    ));
    let reported = gather(&mut received, Duration::from_secs(20)).await;
    // The server's uptime is read later than the local one, by at most the
    // time both gathers took.
    let between = started.elapsed().as_secs();
    assert_eq!(reported.mounts(), expected.mounts());
    let (server, local) = (
        reported.uptime.expect("an uptime"),
        expected.uptime.unwrap(),
    );
    assert!(
        server + 5 >= local && server <= local + between + 5,
        "{server} vs {local}, read up to {between} s apart"
    );
    assert_eq!(
        reported.cpu.expect("a CPU sample").cores,
        expected.cpu.unwrap().cores
    );
    assert_eq!(
        reported.memory.expect("a memory sample").total,
        expected.memory.unwrap().total
    );
    assert_eq!(
        reported.net.map(|n| n.interface),
        expected.net.map(|n| n.interface)
    );
    drop(received);
    timeout(Duration::from_secs(10), stream)
        .await
        .expect("dropping the receiver ends the stream")
        .unwrap();
}

/// Run `command` on the server to its end, and return what it printed.
async fn run_remote(connection: &SshConnection, command: &str) -> String {
    let mut channel = connection.open_session_channel().await.unwrap();
    channel.exec(true, command).await.unwrap();
    let mut output = Vec::new();
    while let Some(msg) = channel.wait().await {
        if let ChannelMsg::Data { data } = msg {
            output.extend_from_slice(&data);
        }
    }
    String::from_utf8(output).unwrap()
}

/// The whole server side of the key setup. The account's file already holds
/// the key other tests sign in with, so it is put back as it was.
#[tokio::test]
async fn an_installed_key_signs_in_and_an_uninstalled_one_does_not() {
    let Some(f) = fixture() else { return };

    let connection = connect_password(&f).await;
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("key");
    let key = host_key();
    key.write_openssh_file(&key_path, LineEnding::LF).unwrap();
    let key_path = key_path.to_str().unwrap();
    let session = SessionConfig {
        host: Some(f.host.clone()),
        port: Some(f.port),
        username: Some(f.user.clone()),
        ..Default::default()
    };
    let proof = || verify(&session, key_path, None, accept_all_verifier(), None);

    let backup = format!(".ssh/authorized_keys.wayterm-{}", unique_tag());
    let save = format!("cp -p .ssh/authorized_keys {backup} && cat {backup}");
    let original = run_remote(&connection, &save).await;
    assert!(!original.is_empty(), "the account has no authorized_keys");

    let before = proof().await;
    let first = install(&connection, key.public_key()).await;
    let second = install(&connection, key.public_key()).await;
    let installed = run_remote(&connection, "cat .ssh/authorized_keys").await;
    let after = proof().await;
    let restore = format!("mv {backup} .ssh/authorized_keys && cat .ssh/authorized_keys");
    assert_eq!(run_remote(&connection, &restore).await, original);

    assert!(
        matches!(before, Err(TransportError::AuthFailed(_))),
        "{before:?}"
    );
    assert_eq!(first, Ok(Installed::Added));
    assert_eq!(second, Ok(Installed::AlreadyThere));
    let line = key.public_key().to_openssh().unwrap();
    assert_eq!(installed, format!("{original}{}\n", line.trim_end()));
    after.expect("the installed key signs in");
}
