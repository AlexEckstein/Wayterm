//! The per-sidebar SFTP task and its client handle.

use std::future::Future;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::{Config, SftpSession};
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::SendError;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::sftp::commands::{DirEntry, Progress, SftpCommand};
use crate::sftp::listing::sort_entries;
use crate::sftp::local::local_task;
use crate::sftp::transfer::{
    Commands, TransferRecord, Transfers, copy_with_progress, open_source, text,
};
use crate::transport::connection::SshConnection;

const COMMAND_QUEUE: usize = 32;
/// How long one request may wait for its reply.
const REQUEST_TIMEOUT_SECS: u64 = 120;
/// Reads in flight for one file. At OpenSSH's 255 KiB a read they fill the
/// SSH channel's window, so more would only wait longer.
const CONCURRENT_READS: usize = 8;
/// STATs in flight while a listing's links are followed.
const LINK_STATS: usize = 32;
/// How long following a listing's links waits for the next answer. Not for
/// all of them: a slow server that keeps answering is not cut short.
const LINK_ANSWER_SECS: u64 = 10;

/// Handle to one SFTP task; clones share it. When the last clone drops,
/// or on [`shutdown`](Self::shutdown), the task cancels its transfers and
/// exits — the shared `SshConnection` stays with the supervisor.
#[derive(Clone)]
pub struct SftpClient {
    tx: mpsc::Sender<SftpCommand>,
    next_transfer_id: Arc<AtomicU64>,
    shutdown: CancellationToken,
    /// See [`start_dir`](Self::start_dir).
    start_dir: Arc<OnceLock<String>>,
}

impl SftpClient {
    /// Spawn the task on the current runtime. No I/O until the first command.
    pub fn new(connection: Arc<SshConnection>) -> Self {
        Self::over(move || {
            let connection = Arc::clone(&connection);
            async move { open_session(&connection).await }
        })
    }

    /// Spawn a task over the sessions `open` gives, which tests stub. A
    /// session is asked where it starts before it serves, until one has
    /// said.
    fn over<Open, Fut>(mut open: Open) -> Self
    where
        Open: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<SftpSession, String>> + Send + 'static,
    {
        let start_dir = Arc::new(OnceLock::new());
        let told = Arc::clone(&start_dir);
        let client = Self::spawn(|rx, shutdown| {
            run_sftp_task(rx, shutdown, move || {
                let opening = open();
                let told = Arc::clone(&told);
                async move {
                    let session = opening.await?;
                    note_start_dir(&session, &told).await;
                    Ok(session)
                }
            })
        });
        Self {
            start_dir,
            ..client
        }
    }

    /// Spawn a task that answers from this machine's own files instead: a
    /// local-shell tab's sidebar (doc 07 §Local tabs).
    pub fn local() -> Self {
        Self::spawn(local_task)
    }

    fn spawn<Task>(
        task: impl FnOnce(mpsc::Receiver<SftpCommand>, CancellationToken) -> Task,
    ) -> Self
    where
        Task: Future<Output = ()> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel(COMMAND_QUEUE);
        let shutdown = CancellationToken::new();
        tokio::spawn(task(rx, shutdown.clone()));
        Self::from_parts(tx, shutdown)
    }

    /// A client whose commands go to `tx` and whose shutdown fires
    /// `shutdown`, whatever serves them.
    pub(crate) fn from_parts(tx: mpsc::Sender<SftpCommand>, shutdown: CancellationToken) -> Self {
        Self {
            tx,
            next_transfer_id: Arc::new(AtomicU64::new(1)),
            shutdown,
            start_dir: Arc::default(),
        }
    }

    /// Where the server's relative paths start (`REALPATH .`), once a
    /// session has opened and said.
    pub fn start_dir(&self) -> Option<&str> {
        self.start_dir.get().map(String::as_str)
    }

    /// Stand in for a server's answer, for a client over a fake task.
    #[cfg(test)]
    pub(crate) fn tell_start_dir(&self, path: &str) {
        let _ = self.start_dir.set(path.to_string());
    }

    /// End the task now: the command in progress is dropped, queued ones
    /// are discarded unanswered, and running transfers are cancelled.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// A fresh id for a `Download`/`Upload`, so `Cancel` can name it.
    pub fn next_transfer_id(&self) -> u64 {
        self.next_transfer_id.fetch_add(1, Ordering::Relaxed)
    }

    pub async fn request(&self, cmd: SftpCommand) -> Result<(), SendError<SftpCommand>> {
        self.tx.send(cmd).await
    }

    /// The task's command channel, for the GTK side's never-blocking
    /// sender (doc 02 §Backpressure).
    pub fn sender(&self) -> mpsc::Sender<SftpCommand> {
        self.tx.clone()
    }
}

/// The session over `stream`, with time for a slow link: replies come in
/// order, so a request also waits for the data ahead of it, and the
/// library's 10 s fail a transfer that is still moving. A dead link is for
/// SSH keepalives to find (doc 07 §Transfers).
async fn new_session<S>(stream: S) -> Result<SftpSession, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let config = Config {
        max_concurrent_reads: CONCURRENT_READS,
        request_timeout_secs: REQUEST_TIMEOUT_SECS,
        ..Config::default()
    };
    SftpSession::new_with_config(stream, config)
        .await
        .map_err(text)
}

/// The session consumes the channel, so it is built here rather than in the
/// connection seam.
async fn open_session(connection: &SshConnection) -> Result<SftpSession, String> {
    let channel = connection.open_sftp_channel().await.map_err(text)?;
    let session = new_session(channel.into_stream()).await?;
    tracing::info!(
        host = %connection.host(),
        port = connection.port(),
        "SFTP session opened"
    );
    Ok(session)
}

/// Ask `session` where its relative paths start, which is elsewhere than
/// the login's directory under `sftp-server -d`. A server that does not
/// say leaves it unknown.
async fn note_start_dir(session: &SftpSession, told: &OnceLock<String>) {
    if told.get().is_none()
        && let Ok(path) = session.canonicalize(".").await
        && path.starts_with('/')
    {
        let _ = told.set(path);
    }
}

/// Serve commands until every sender is gone or `shutdown` fires; `open`
/// is the session opener (stubbed in tests). `shutdown` interrupts it
/// anywhere, even inside a command's own await.
async fn run_sftp_task<Open, Fut>(
    rx: mpsc::Receiver<SftpCommand>,
    shutdown: CancellationToken,
    open: Open,
) where
    Open: FnMut() -> Fut,
    Fut: Future<Output = Result<SftpSession, String>>,
{
    let transfers = Transfers::default();
    let serving = serve(Commands::new(rx), open, &transfers);
    transfers.serve_until(&shutdown, serving).await;
    tracing::debug!("SFTP task ended");
}

async fn serve<Open, Fut>(mut commands: Commands, mut open: Open, transfers: &Transfers)
where
    Open: FnMut() -> Fut,
    Fut: Future<Output = Result<SftpSession, String>>,
{
    let mut sftp: Option<Arc<SftpSession>> = None;
    // Any failure may mean a dead session, and reopening one is cheap: the
    // command after a failed one, or a failed transfer, opens a new one.
    let failed = Arc::new(AtomicBool::new(false));

    while let Some(cmd) = commands.next().await {
        if failed.swap(false, Ordering::SeqCst) {
            sftp = None;
        }
        if let SftpCommand::Cancel { transfer_id } = cmd {
            transfers.cancel(transfer_id);
            continue;
        }
        let (session, cmd) = match &sftp {
            Some(session) => (Arc::clone(session), cmd),
            None => {
                // Back in the queue while the session opens, where a
                // Cancel finds it.
                commands.put_back(cmd);
                let opened = commands.during(transfers, open()).await;
                let Some(cmd) = commands.next().await else {
                    break;
                };
                match opened {
                    Ok(session) => (Arc::clone(sftp.insert(Arc::new(session))), cmd),
                    Err(err) => {
                        tracing::warn!(error = %err, "SFTP session failed to open");
                        cmd.fail(&err);
                        continue;
                    }
                }
            }
        };
        let running = dispatch(session, cmd, transfers, &failed);
        commands.during(transfers, running).await;
    }
}

/// Note a failure in `failed` on its way to whoever asked.
fn noted<T>(failed: &AtomicBool, result: Result<T, String>) -> Result<T, String> {
    if result.is_err() {
        failed.store(true, Ordering::SeqCst);
    }
    result
}

/// Run one command. A transfer runs on, answering when it ends; a
/// cancelled one is dropped mid-flight, and so notes no failure.
async fn dispatch(
    session: Arc<SftpSession>,
    cmd: SftpCommand,
    transfers: &Transfers,
    failed: &Arc<AtomicBool>,
) {
    match cmd {
        SftpCommand::Cd { path, reply } => {
            let _ = reply.send(noted(failed, list_dir(&session, &path, failed).await));
        }
        SftpCommand::Delete { path, reply } => {
            let _ = reply.send(noted(failed, delete(&session, &path).await));
        }
        SftpCommand::Rename { from, to, reply } => {
            let renamed = session.rename(&from, &to).await.map_err(text);
            let _ = reply.send(noted(failed, renamed));
        }
        SftpCommand::Mkdir { path, reply } => {
            let made = session.create_dir(&path).await.map_err(text);
            let _ = reply.send(noted(failed, made));
        }
        SftpCommand::Download {
            transfer_id,
            remote_path,
            local_path,
            progress,
            reply,
        } => {
            let failed = Arc::clone(failed);
            transfers.spawn(transfer_id, reply, async move {
                let record =
                    TransferRecord::start("download", transfer_id, &local_path, &remote_path);
                let done = download_file(&session, &remote_path, &local_path, &progress).await;
                record.finish(&done);
                noted(&failed, done)
            });
        }
        SftpCommand::Upload {
            transfer_id,
            local_path,
            remote_path,
            progress,
            reply,
        } => {
            let failed = Arc::clone(failed);
            transfers.spawn(transfer_id, reply, async move {
                let record =
                    TransferRecord::start("upload", transfer_id, &local_path, &remote_path);
                let done = upload_file(&session, &local_path, &remote_path, &progress).await;
                record.finish(&done);
                noted(&failed, done)
            });
        }
        SftpCommand::Cancel { .. } => {}
    }
}

/// List `path`: directories first, then case-insensitive by name. A link
/// shows as what it points to, so a linked directory opens; one that cannot
/// be followed shows as itself. When the links in flight go unanswered for
/// [`LINK_ANSWER_SECS`] the following ends, which is noted in `failed`.
async fn list_dir(
    sftp: &Arc<SftpSession>,
    path: &str,
    failed: &AtomicBool,
) -> Result<Vec<DirEntry>, String> {
    let mut entries = Vec::new();
    let mut links = Vec::new();
    for entry in sftp.read_dir(path).await.map_err(text)? {
        let attrs = entry.metadata();
        if attrs.is_symlink() {
            links.push((entries.len(), entry.path()));
        }
        entries.push((entry.file_name(), attrs));
    }

    // A listing reports a link itself. STAT follows it at a round trip
    // each, so several run at once.
    let mut links = links.into_iter();
    let mut stats = JoinSet::new();
    loop {
        for (index, link) in links.by_ref().take(LINK_STATS - stats.len()) {
            let sftp = Arc::clone(sftp);
            stats.spawn(async move { (index, sftp.metadata(link).await) });
        }
        let limit = Duration::from_secs(LINK_ANSWER_SECS);
        match tokio::time::timeout(limit, stats.join_next()).await {
            Ok(None) => break,
            Ok(Some(Ok((index, Ok(target))))) => entries[index].1 = target,
            // The server answers one request at a time, so a target that
            // hangs holds up every request behind it, in this session.
            Err(_) | Ok(Some(Ok((_, Err(SftpError::Timeout))))) => {
                failed.store(true, Ordering::SeqCst);
                break;
            }
            Ok(Some(_)) => {}
        }
    }

    let mut result: Vec<DirEntry> = entries
        .into_iter()
        .map(|(name, attrs)| {
            DirEntry::new(
                name,
                attrs.size.unwrap_or(0),
                attrs.mtime,
                attrs.permissions,
                attrs.is_dir(),
            )
        })
        .collect();
    sort_entries(&mut result);
    Ok(result)
}

/// russh-sftp 4 splits removal into file/dir calls, so stat first.
async fn delete(sftp: &SftpSession, path: &str) -> Result<(), String> {
    let attrs = sftp.symlink_metadata(path).await.map_err(text)?;
    if attrs.is_dir() {
        sftp.remove_dir(path).await
    } else {
        sftp.remove_file(path).await
    }
    .map_err(text)
}

/// The mode a transfer creates its file with, from the source's. Its owner
/// can always read and write it: a retry has to reopen the file, and an
/// editor to save it.
fn new_file_mode(source: Option<u32>) -> u32 {
    source.unwrap_or(0) & 0o777 | 0o600
}

async fn download_file(
    sftp: &SftpSession,
    remote_path: &str,
    local_path: &str,
    progress: &mpsc::Sender<Progress>,
) -> Result<u64, String> {
    let mut remote = sftp.open(remote_path).await.map_err(text)?;
    let attrs = remote.metadata().await.unwrap_or_default();
    let total = attrs.size.unwrap_or(0);
    // Opening a FIFO would wait for its reader on a thread no cancel reaches.
    if let Ok(existing) = tokio::fs::metadata(local_path).await
        && !existing.is_file()
    {
        return Err(format!("{local_path} is not a regular file"));
    }
    let mut local = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(new_file_mode(attrs.permissions))
        .open(local_path)
        .await
        .map_err(text)?;
    let transferred = copy_with_progress(&mut remote, &mut local, total, progress).await?;
    // tokio writes in the background: only the flush reports a failed last
    // write (a full disk), which would leave the local file short.
    local.flush().await.map_err(text)?;
    Ok(transferred)
}

/// A failed flush or close fails the upload: flushing drains the server's
/// write acknowledgements, so the remote file may be incomplete.
async fn upload_file(
    sftp: &SftpSession,
    local_path: &str,
    remote_path: &str,
    progress: &mpsc::Sender<Progress>,
) -> Result<u64, String> {
    let (local, meta) = open_source(local_path).await?;
    // Sent with the OPEN, so a private file is never readable by others on
    // the way; a server applies it only to a file it creates.
    let attrs = FileAttributes {
        permissions: Some(new_file_mode(Some(meta.mode()))),
        ..FileAttributes::empty()
    };
    let flags = OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE;
    let mut remote = sftp
        .open_with_flags_and_attributes(remote_path, flags, attrs)
        .await
        .map_err(text)?;
    let transferred = copy_with_progress(local, &mut remote, meta.len(), progress).await?;
    remote.flush().await.map_err(text)?;
    remote.close().await.map_err(text)?;
    Ok(transferred)
}

#[cfg(test)]
mod tests;
