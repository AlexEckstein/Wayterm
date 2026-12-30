use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use russh_sftp::protocol::{
    Attrs, Data, FileAttributes, Handle, OpenFlags, SftpHandle, SftpString, Status, StatusCode,
};
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::*;

async fn expect_err<T: std::fmt::Debug>(rx: oneshot::Receiver<Result<T, String>>) -> String {
    timeout(Duration::from_secs(5), rx)
        .await
        .expect("reply timed out")
        .expect("task exited without replying")
        .expect_err("expected an error reply")
}

#[tokio::test]
async fn failed_session_open_replies_error_and_reopens_on_every_command() {
    let opens = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel::<SftpCommand>(16);
    let task = tokio::spawn({
        let opens = Arc::clone(&opens);
        run_sftp_task(rx, CancellationToken::new(), move || {
            opens.fetch_add(1, Ordering::SeqCst);
            async { Err::<SftpSession, String>("subsystem unavailable".to_string()) }
        })
    });

    let (reply, reply_rx) = oneshot::channel();
    tx.send(SftpCommand::Cd {
        path: ".".into(),
        reply,
    })
    .await
    .unwrap();
    let err = expect_err(reply_rx).await;
    assert!(err.contains("subsystem unavailable"), "got: {err}");

    let (progress, _keep) = mpsc::channel(4);
    let (reply, reply_rx) = oneshot::channel();
    tx.send(SftpCommand::Download {
        transfer_id: 1,
        remote_path: "/remote".into(),
        local_path: "/local".into(),
        progress,
        reply,
    })
    .await
    .unwrap();
    let err = expect_err(reply_rx).await;
    assert!(err.contains("subsystem unavailable"), "got: {err}");

    let (reply, reply_rx) = oneshot::channel();
    tx.send(SftpCommand::Mkdir {
        path: "/tmp/x".into(),
        reply,
    })
    .await
    .unwrap();
    expect_err(reply_rx).await;

    let (reply, reply_rx) = oneshot::channel();
    tx.send(SftpCommand::Rename {
        from: "a".into(),
        to: "b".into(),
        reply,
    })
    .await
    .unwrap();
    expect_err(reply_rx).await;

    let (reply, reply_rx) = oneshot::channel();
    tx.send(SftpCommand::Delete {
        path: "a".into(),
        reply,
    })
    .await
    .unwrap();
    expect_err(reply_rx).await;

    let (progress, _keep) = mpsc::channel(4);
    let (reply, reply_rx) = oneshot::channel();
    tx.send(SftpCommand::Upload {
        transfer_id: 2,
        local_path: "/local".into(),
        remote_path: "/remote".into(),
        progress,
        reply,
    })
    .await
    .unwrap();
    expect_err(reply_rx).await;

    assert_eq!(
        opens.load(Ordering::SeqCst),
        6,
        "every command after a failure must retry the lazy session open"
    );

    // Cancel needs no session — and no reply.
    tx.send(SftpCommand::Cancel { transfer_id: 1 })
        .await
        .unwrap();
    drop(tx);
    timeout(Duration::from_secs(5), task)
        .await
        .expect("task must exit when all senders drop")
        .expect("task panicked");
    assert_eq!(
        opens.load(Ordering::SeqCst),
        6,
        "Cancel and channel close must not open a session"
    );
}

/// A session that fails to open is logged with the opener's error.
#[tokio::test]
async fn a_failed_session_open_is_logged_as_a_warning() {
    let (buffer, guard) = crate::logging::tests::capture(None);
    let (tx, rx) = mpsc::channel::<SftpCommand>(4);
    let task = tokio::spawn(run_sftp_task(rx, CancellationToken::new(), || async {
        Err::<SftpSession, String>("subsystem unavailable".to_string())
    }));

    let (reply, reply_rx) = oneshot::channel();
    tx.send(SftpCommand::Cd {
        path: ".".into(),
        reply,
    })
    .await
    .unwrap();
    expect_err(reply_rx).await;
    drop(tx);
    timeout(Duration::from_secs(5), task)
        .await
        .expect("task must exit when all senders drop")
        .expect("task panicked");
    drop(guard);

    let output = buffer.contents();
    let line = output
        .lines()
        .find(|line| line.contains("SFTP session failed to open"))
        .unwrap_or_else(|| panic!("no failure line in: {output}"));
    assert!(line.contains("WARN"), "{line}");
    assert!(line.contains("subsystem unavailable"), "{line}");
}

#[tokio::test]
async fn task_exits_only_when_the_last_sender_drops() {
    let (tx, rx) = mpsc::channel::<SftpCommand>(4);
    let tx2 = tx.clone();
    let mut task = tokio::spawn(run_sftp_task(rx, CancellationToken::new(), || async {
        Err::<SftpSession, String>("no server".to_string())
    }));

    drop(tx);
    let exited_early = timeout(Duration::from_millis(100), &mut task).await.is_ok();
    assert!(
        !exited_early,
        "task must keep running while any sender is alive"
    );

    drop(tx2);
    timeout(Duration::from_secs(5), task)
        .await
        .expect("task must exit once the last sender drops")
        .expect("task panicked");
}

#[tokio::test]
async fn shutdown_interrupts_a_stuck_command_and_discards_the_queue() {
    let opens = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel::<SftpCommand>(4);
    let shutdown = CancellationToken::new();
    let task = tokio::spawn({
        let opens = Arc::clone(&opens);
        run_sftp_task(rx, shutdown.clone(), move || {
            opens.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<Result<SftpSession, String>>()
        })
    });
    let (reply, stuck) = oneshot::channel();
    tx.send(SftpCommand::Cd {
        path: ".".into(),
        reply,
    })
    .await
    .unwrap();
    let (reply, queued) = oneshot::channel();
    tx.send(SftpCommand::Delete {
        path: "a".into(),
        reply,
    })
    .await
    .unwrap();
    while opens.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }

    shutdown.cancel();
    timeout(Duration::from_secs(5), task)
        .await
        .expect("task must exit on shutdown while a sender lives")
        .expect("task panicked");
    assert!(stuck.await.is_err(), "the stuck command must be dropped");
    assert!(queued.await.is_err(), "a queued command must not run");
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    drop(tx);
}

const REMOTE_BODY: &[u8] = b"from the server";

/// A server with one file, of mode `permissions`. While that is read, it
/// notes the mode of the download's `local` file.
struct OneFileServer {
    permissions: Option<u32>,
    local: PathBuf,
    mode_while_read: Arc<std::sync::Mutex<Option<u32>>>,
}

impl russh_sftp::server::Handler for OneFileServer {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn open(
        &mut self,
        id: u32,
        _: SftpString,
        _: OpenFlags,
        _: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        Ok(Handle {
            id,
            handle: "file".into(),
        })
    }

    async fn close(&mut self, id: u32, _: SftpHandle) -> Result<Status, StatusCode> {
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }

    async fn read(
        &mut self,
        id: u32,
        _: SftpHandle,
        offset: u64,
        _: u32,
    ) -> Result<Data, StatusCode> {
        *self.mode_while_read.lock().unwrap() = Some(mode(&self.local));
        if offset >= REMOTE_BODY.len() as u64 {
            return Err(StatusCode::Eof);
        }
        let data = REMOTE_BODY[offset as usize..].to_vec();
        Ok(Data { id, data })
    }

    async fn fstat(&mut self, id: u32, _: SftpHandle) -> Result<Attrs, StatusCode> {
        let attrs = FileAttributes {
            size: Some(REMOTE_BODY.len() as u64),
            permissions: self.permissions,
            ..FileAttributes::default()
        };
        Ok(Attrs { id, attrs })
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

/// Download a remote file of mode `permissions` to `local`; the mode
/// `local` had while the content arrived.
async fn download(permissions: Option<u32>, local: &Path) -> u32 {
    let mode_while_read = Arc::default();
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let server = OneFileServer {
        permissions,
        local: local.to_owned(),
        mode_while_read: Arc::clone(&mode_while_read),
    };
    russh_sftp::server::run(theirs, server).await;
    let sftp = SftpSession::new(ours).await.unwrap();
    let (progress, _keep) = mpsc::channel(4);
    let done = download_file(&sftp, "/remote", &local.to_string_lossy(), &progress).await;
    assert_eq!(done, Ok(REMOTE_BODY.len() as u64));
    assert_eq!(std::fs::read(local).unwrap(), REMOTE_BODY);
    let seen = mode_while_read.lock().unwrap().take();
    seen.expect("the server was never read")
}

#[tokio::test]
async fn a_download_creates_its_file_with_the_remote_mode_less_the_umask() {
    let tmp = tempfile::tempdir().unwrap();
    let probe = tmp.path().join("probe");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o777);
    options.open(&probe).unwrap();
    let umask = !mode(&probe);

    for (remote, wanted) in [
        (Some(0o100_600), 0o600),
        (Some(0o100_640), 0o640),
        (Some(0o100_755), 0o755),
        (Some(0o107_777), 0o777),
        (Some(0o100_400), 0o600),
        (Some(0o100_444), 0o644),
        (Some(0o100_000), 0o600),
        (None, 0o600),
    ] {
        let name = remote.map_or("unreported".into(), |mode| format!("{mode:o}"));
        let local = tmp.path().join(&name);
        let while_read = download(remote, &local).await;
        assert_eq!(while_read, wanted & !umask, "{name} while it is read");
        assert_eq!(mode(&local), while_read, "{name}");
        // Over what it left, as a retry goes.
        download(remote, &local).await;
    }
}

#[tokio::test]
async fn a_download_over_a_file_keeps_that_files_mode() {
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path().join("old");
    std::fs::write(&local, b"a longer body than the new one").unwrap();
    for kept in [0o600, 0o640] {
        std::fs::set_permissions(&local, PermissionsExt::from_mode(kept)).unwrap();
        assert_eq!(download(Some(0o100_755), &local).await, kept);
        assert_eq!(mode(&local), kept);
    }
}

/// A server behind a slow link: every read and write takes `REPLY`, one
/// after the other, so each request also waits for those ahead of it.
struct SlowServer;

impl SlowServer {
    const REPLY: Duration = Duration::from_secs(5);
    const SIZE: u64 = 8 << 20;
}

impl russh_sftp::server::Handler for SlowServer {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn open(
        &mut self,
        id: u32,
        _: SftpString,
        _: OpenFlags,
        _: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        Ok(Handle {
            id,
            handle: "file".into(),
        })
    }

    async fn close(&mut self, id: u32, _: SftpHandle) -> Result<Status, StatusCode> {
        Ok(ok_status(id))
    }

    async fn read(
        &mut self,
        id: u32,
        _: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, StatusCode> {
        if offset >= Self::SIZE {
            return Err(StatusCode::Eof);
        }
        tokio::time::sleep(Self::REPLY).await;
        let len = u64::from(len).min(Self::SIZE - offset);
        let data = vec![7; len as usize];
        Ok(Data { id, data })
    }

    async fn write(
        &mut self,
        id: u32,
        _: SftpHandle,
        _: u64,
        _: Vec<u8>,
    ) -> Result<Status, StatusCode> {
        tokio::time::sleep(Self::REPLY).await;
        Ok(ok_status(id))
    }
}

fn ok_status(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}

/// A session with `server`, set up as the task sets one up, over a pipe
/// that takes as much as an SSH channel's window.
async fn serve(server: impl russh_sftp::server::Handler + Send + 'static) -> SftpSession {
    let (ours, theirs) = tokio::io::duplex(2 << 20);
    russh_sftp::server::run(theirs, server).await;
    new_session(ours).await.expect("a session")
}

#[tokio::test(start_paused = true)]
async fn a_slow_transfer_that_keeps_moving_completes() {
    let tmp = tempfile::tempdir().unwrap();
    let sftp = serve(SlowServer).await;
    let (progress, _keep) = mpsc::channel(4);

    let local = tmp.path().join("down").to_string_lossy().into_owned();
    let done = download_file(&sftp, "/remote", &local, &progress).await;
    assert_eq!(done, Ok(SlowServer::SIZE), "download");

    let source = tmp.path().join("up");
    std::fs::write(&source, vec![7; 1 << 20]).unwrap();
    let done = upload_file(&sftp, &source.to_string_lossy(), "/remote", &progress).await;
    assert_eq!(done, Ok(1 << 20), "upload");
}
