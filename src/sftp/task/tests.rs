use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status,
    StatusCode,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout};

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

/// Opening a FIFO would wait for its reader on a thread no cancel reaches.
#[tokio::test]
async fn a_download_is_only_written_to_a_regular_file() {
    let tmp = tempfile::tempdir().unwrap();
    let pipe = tmp.path().join("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.expect("mkfifo").success());
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let server = OneFileServer {
        permissions: None,
        local: pipe.clone(),
        mode_while_read: Arc::default(),
    };
    russh_sftp::server::run(theirs, server).await;
    let sftp = SftpSession::new(ours).await.unwrap();
    let (progress, _keep) = mpsc::channel(4);

    for target in [pipe.as_path(), Path::new("/dev/null"), tmp.path()] {
        let path = target.to_string_lossy();
        let download = download_file(&sftp, "/remote", &path, &progress);
        let done = timeout(Duration::from_secs(5), download).await;
        // A reader lets an open still waiting return, so that a failure here
        // does not hang the test.
        let mut reader = std::fs::OpenOptions::new();
        reader.read(true).custom_flags(libc::O_NONBLOCK);
        let _reader = reader.open(target).unwrap();
        let err = done.expect("it waited for a reader").unwrap_err();
        assert_eq!(err, format!("{path} is not a regular file"));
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
async fn session_with(server: impl russh_sftp::server::Handler + Send + 'static) -> SftpSession {
    let (ours, theirs) = tokio::io::duplex(2 << 20);
    russh_sftp::server::run(theirs, server).await;
    new_session(ours).await.expect("a session")
}

#[tokio::test(start_paused = true)]
async fn a_slow_transfer_that_keeps_moving_completes() {
    let tmp = tempfile::tempdir().unwrap();
    let sftp = session_with(SlowServer).await;
    let (progress, _keep) = mpsc::channel(4);

    let local = tmp.path().join("down").to_string_lossy().into_owned();
    let done = download_file(&sftp, "/remote", &local, &progress).await;
    assert_eq!(done, Ok(SlowServer::SIZE), "download");

    let source = tmp.path().join("up");
    std::fs::write(&source, vec![7; 1 << 20]).unwrap();
    let done = upload_file(&sftp, &source.to_string_lossy(), "/remote", &progress).await;
    assert_eq!(done, Ok(1 << 20), "upload");
}

/// A server with three directories. `/dir` holds a file, a directory, a link
/// to each and a link to nothing; `/many` holds `MANY` links to a
/// directory, and so does `/hung`, where the target of one never answers.
/// A listing reports a link as a link, as OpenSSH's does.
#[derive(Default)]
struct LinkServer {
    path: String,
    listed: bool,
    /// What each `STAT` takes to answer.
    stat_takes: Duration,
}

const MANY: usize = 100;

/// A day after the epoch for what links point to; the epoch for the rest.
fn attrs(mode: u32, size: u64, mtime: u32) -> FileAttributes {
    FileAttributes {
        size: Some(size),
        permissions: Some(mode),
        mtime: Some(mtime),
        ..FileAttributes::default()
    }
}

impl russh_sftp::server::Handler for LinkServer {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, StatusCode> {
        (self.path, self.listed) = (path, false);
        Ok(Handle {
            id,
            handle: "dir".into(),
        })
    }

    async fn readdir(&mut self, id: u32, _: SftpHandle) -> Result<Name, StatusCode> {
        if std::mem::replace(&mut self.listed, true) {
            return Err(StatusCode::Eof);
        }
        let link = |name: String| File::new(name, attrs(0o120_777, 3, 0));
        let files = if self.path != "/dir" {
            (0..MANY).map(|n| link(format!("{n}"))).collect()
        } else {
            vec![
                File::new("plain", attrs(0o100_640, 5, 0)),
                File::new("real", attrs(0o040_755, 4096, 0)),
                link("to-dir".into()),
                link("to-file".into()),
                link("dangling".into()),
            ]
        };
        Ok(Name { id, files })
    }

    async fn close(&mut self, id: u32, _: SftpHandle) -> Result<Status, StatusCode> {
        Ok(ok_status(id))
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, StatusCode> {
        tokio::time::sleep(self.stat_takes).await;
        let attrs = match path.as_str() {
            "/dir/to-dir" => attrs(0o040_700, 4096, 86_400),
            "/dir/to-file" => attrs(0o100_600, 9, 86_400),
            "/hung/10" => std::future::pending().await,
            _ if path.starts_with("/many/") || path.starts_with("/hung/") => {
                attrs(0o040_700, 4096, 86_400)
            }
            _ => return Err(StatusCode::NoSuchFile),
        };
        Ok(Attrs { id, attrs })
    }
}

#[tokio::test]
async fn a_link_is_listed_as_what_it_points_to() {
    let sftp = Arc::new(session_with(LinkServer::default()).await);
    let failed = AtomicBool::new(false);
    let entries = list_dir(&sftp, "/dir", &failed).await.expect("a listing");
    let shown: Vec<_> = entries
        .iter()
        .map(|entry| {
            let day = &entry.modified[..10];
            let permissions = entry.permissions.as_str();
            (
                entry.name.as_str(),
                entry.is_dir,
                entry.size,
                permissions,
                day,
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("real", true, 4096, "rwxr-xr-x", "1970-01-01"),
            ("to-dir", true, 4096, "rwx------", "1970-01-02"),
            ("dangling", false, 3, "rwxrwxrwx", "1970-01-01"),
            ("plain", false, 5, "rw-r-----", "1970-01-01"),
            ("to-file", false, 9, "rw-------", "1970-01-02"),
        ]
    );
}

/// Passes SFTP packets on in their order, each `late` after it came, and
/// tells `seen` the type of each.
async fn relay(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin + Send + 'static,
    late: Duration,
    seen: impl Fn(u8),
) {
    let (tx, mut rx) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    tokio::spawn(async move {
        while let Some((due, packet)) = rx.recv().await {
            tokio::time::sleep_until(due).await;
            if to.write_all(&packet).await.is_err() {
                break;
            }
        }
    });
    while let Ok(length) = from.read_u32().await {
        let mut packet = length.to_be_bytes().to_vec();
        packet.resize(4 + length as usize, 0);
        if from.read_exact(&mut packet[4..]).await.is_err() {
            break;
        }
        seen(packet[4]);
        let _ = tx.send((Instant::now() + late, packet));
    }
}

/// One at a time would take a round trip for each link, and all at once
/// puts no limit on what one listing asks of the server.
#[tokio::test(start_paused = true)]
async fn links_are_followed_a_bounded_number_at_a_time() {
    const STAT: u8 = 17;
    const ATTRS: u8 = 105;
    let (ours, near) = tokio::io::duplex(64 * 1024);
    let (far, theirs) = tokio::io::duplex(64 * 1024);
    russh_sftp::server::run(theirs, LinkServer::default()).await;

    let unanswered = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let (near_read, near_write) = tokio::io::split(near);
    let (far_read, far_write) = tokio::io::split(far);
    let (sent, answered) = (Arc::clone(&unanswered), Arc::clone(&unanswered));
    let peak = Arc::clone(&most);
    tokio::spawn(relay(
        near_read,
        far_write,
        Duration::from_secs(1),
        move |kind| {
            if kind == STAT {
                peak.fetch_max(sent.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            }
        },
    ));
    tokio::spawn(relay(far_read, near_write, Duration::ZERO, move |kind| {
        if kind == ATTRS {
            answered.fetch_sub(1, Ordering::SeqCst);
        }
    }));

    let sftp = Arc::new(new_session(ours).await.expect("a session"));
    let failed = AtomicBool::new(false);
    let entries = list_dir(&sftp, "/many", &failed).await.expect("a listing");
    assert_eq!(entries.len(), MANY);
    assert!(entries.iter().all(|entry| entry.is_dir));
    assert_eq!(most.load(Ordering::SeqCst), LINK_STATS);
}

/// The listing of `path` the task answers with.
async fn listed(tx: &mpsc::Sender<SftpCommand>, path: &str) -> Vec<DirEntry> {
    let (reply, answer) = oneshot::channel();
    let path = path.into();
    tx.send(SftpCommand::Cd { path, reply }).await.unwrap();
    let answer = timeout(Duration::from_secs(3600), answer).await;
    answer
        .expect("no end")
        .expect("a reply")
        .expect("a listing")
}

/// The server answers one request at a time, so a link whose target hangs
/// holds every request behind it.
#[tokio::test(start_paused = true)]
async fn a_link_that_hangs_the_server_costs_one_wait() {
    let (tx, rx) = mpsc::channel(8);
    let task = tokio::spawn(run_sftp_task(rx, CancellationToken::new(), || async {
        Ok(session_with(LinkServer::default()).await)
    }));

    let started = Instant::now();
    let entries = listed(&tx, "/hung").await;
    assert_eq!(started.elapsed().as_secs(), LINK_ANSWER_SECS);
    assert_eq!(entries.len(), MANY);
    // The ten answered before it were followed, the rest show as links.
    assert_eq!(entries.iter().filter(|entry| entry.is_dir).count(), 10);

    // That server is still stuck: the next command needs a new session.
    let started = Instant::now();
    assert_eq!(listed(&tx, "/dir").await.len(), 5);
    assert_eq!(started.elapsed().as_secs(), 0);

    drop(tx);
    task.await.unwrap();
}

/// The limit is on the wait for the next answer, not on the whole: a server
/// that is slow but answers has every link followed.
#[tokio::test(start_paused = true)]
async fn a_slow_server_has_every_link_followed() {
    let server = LinkServer {
        stat_takes: Duration::from_secs(8),
        ..LinkServer::default()
    };
    let sftp = Arc::new(session_with(server).await);
    let failed = AtomicBool::new(false);
    let started = Instant::now();
    let entries = list_dir(&sftp, "/dir", &failed).await.expect("a listing");
    assert_eq!(started.elapsed().as_secs(), 3 * 8, "three links in turn");
    let followed: Vec<_> = entries
        .iter()
        .map(|entry| (entry.name.as_str(), entry.is_dir, entry.size))
        .collect();
    assert_eq!(
        followed,
        [
            ("real", true, 4096),
            ("to-dir", true, 4096),
            ("dangling", false, 3),
            ("plain", false, 5),
            ("to-file", false, 9),
        ]
    );
    assert!(!failed.load(Ordering::SeqCst), "the session is kept");
}

/// Notes the mode each OPEN asks a new file to have.
struct OpenRecorder(Arc<std::sync::Mutex<Vec<Option<u32>>>>);

impl russh_sftp::server::Handler for OpenRecorder {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn open(
        &mut self,
        id: u32,
        _: SftpString,
        _: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        self.0.lock().unwrap().push(attrs.permissions);
        Ok(Handle {
            id,
            handle: "file".into(),
        })
    }

    async fn write(
        &mut self,
        id: u32,
        _: SftpHandle,
        _: u64,
        _: Vec<u8>,
    ) -> Result<Status, StatusCode> {
        Ok(ok_status(id))
    }

    async fn close(&mut self, id: u32, _: SftpHandle) -> Result<Status, StatusCode> {
        Ok(ok_status(id))
    }
}

#[tokio::test]
async fn an_upload_asks_for_the_mode_of_its_source() {
    let tmp = tempfile::tempdir().unwrap();
    let asked = Arc::default();
    let sftp = session_with(OpenRecorder(Arc::clone(&asked))).await;
    let (progress, _keep) = mpsc::channel(4);

    for (source, wanted) in [
        (0o600, 0o600),
        (0o755, 0o755),
        (0o4750, 0o750),
        (0o444, 0o644),
    ] {
        let local = tmp.path().join(format!("{source:o}"));
        std::fs::write(&local, b"secret").unwrap();
        std::fs::set_permissions(&local, PermissionsExt::from_mode(source)).unwrap();
        let done = upload_file(&sftp, &local.to_string_lossy(), "/remote", &progress).await;
        assert_eq!(done, Ok(6), "{source:o}");
        assert_eq!(
            asked.lock().unwrap().pop(),
            Some(Some(wanted)),
            "{source:o}"
        );
    }
}

/// A server that opens a file and then answers nothing: `reading` is told
/// when it has stopped at a READ.
struct StalledServer {
    reading: Arc<tokio::sync::Notify>,
}

impl russh_sftp::server::Handler for StalledServer {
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

    async fn read(&mut self, _: u32, _: SftpHandle, _: u64, _: u32) -> Result<Data, StatusCode> {
        self.reading.notify_one();
        std::future::pending().await
    }
}

/// Send a download of `/remote` to `local`; its reply.
async fn start_download(
    tx: &mpsc::Sender<SftpCommand>,
    transfer_id: u64,
    local: &Path,
) -> oneshot::Receiver<Result<u64, String>> {
    let (progress, _) = mpsc::channel(4);
    let (reply, answer) = oneshot::channel();
    tx.send(SftpCommand::Download {
        transfer_id,
        remote_path: "/remote".into(),
        local_path: local.to_string_lossy().into_owned(),
        progress,
        reply,
    })
    .await
    .unwrap();
    answer
}

/// Cancel transfer `transfer_id`, whose answer must not wait for anything
/// the server is still owed.
async fn cancel_at_once(
    tx: &mpsc::Sender<SftpCommand>,
    transfer_id: u64,
    answer: oneshot::Receiver<Result<u64, String>>,
) {
    tx.send(SftpCommand::Cancel { transfer_id }).await.unwrap();
    let result = timeout(Duration::from_secs(1), answer)
        .await
        .unwrap_or_else(|_| panic!("cancel of transfer {transfer_id} had to wait"))
        .expect("a reply");
    assert_eq!(result, Err("transfer cancelled".into()));
}

#[tokio::test(start_paused = true)]
async fn a_cancel_does_not_wait_for_a_listing() {
    let tmp = tempfile::tempdir().unwrap();
    let reading = Arc::new(tokio::sync::Notify::new());
    let server = Arc::clone(&reading);
    let (tx, rx) = mpsc::channel(8);
    let task = tokio::spawn(run_sftp_task(rx, CancellationToken::new(), move || {
        let reading = Arc::clone(&server);
        async { Ok(session_with(StalledServer { reading }).await) }
    }));

    let running = start_download(&tx, 1, &tmp.path().join("first")).await;
    reading.notified().await;
    let (reply, listing) = oneshot::channel();
    let path = "/".into();
    tx.send(SftpCommand::Cd { path, reply }).await.unwrap();
    let queued = start_download(&tx, 2, &tmp.path().join("second")).await;

    cancel_at_once(&tx, 2, queued).await;
    cancel_at_once(&tx, 1, running).await;
    // The listing was left to run, to its time limit.
    let listed = timeout(Duration::from_secs(600), listing).await;
    let listed = listed.expect("no end").expect("a reply");
    assert!(listed.is_err(), "the server never answered it");
    // The transfer cancelled while it waited never started.
    assert!(!tmp.path().join("second").exists());
    drop(tx);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_cancel_does_not_wait_for_the_session_to_open() {
    let (tx, rx) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(run_sftp_task(rx, shutdown.clone(), || {
        std::future::pending::<Result<SftpSession, String>>()
    }));

    let waiting = start_download(&tx, 1, Path::new("/nowhere")).await;
    cancel_at_once(&tx, 1, waiting).await;
    shutdown.cancel();
    task.await.unwrap();
}

/// A server started with `sftp-server -d /srv/data`, as far as `REALPATH`.
struct StartedElsewhere;

impl russh_sftp::server::Handler for StartedElsewhere {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, StatusCode> {
        assert_eq!(path, ".");
        let files = vec![File::dummy("/srv/data")];
        Ok(Name { id, files })
    }
}

#[tokio::test]
async fn the_client_learns_where_the_server_starts() {
    let client = SftpClient::over(|| async { Ok(session_with(StartedElsewhere).await) });
    assert_eq!(client.start_dir(), None, "before any command");

    let (reply, reply_rx) = oneshot::channel();
    let made = SftpCommand::Mkdir {
        path: "d".into(),
        reply,
    };
    client.request(made).await.unwrap();
    expect_err(reply_rx).await;
    assert_eq!(client.start_dir(), Some("/srv/data"));
    client.shutdown();
}
