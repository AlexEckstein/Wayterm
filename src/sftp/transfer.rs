//! What the SFTP task and the local file task share: their command queue,
//! running transfers that `Cancel` and a shutdown can stop, and the copy
//! loop (doc 07 §Transfers).

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::sftp::commands::{Progress, SftpCommand};

const TRANSFER_BUF_SIZE: usize = 32 * 1024;
/// How many of one task's transfers run at once. Each holds its local file
/// open, so a large drop would otherwise run out of descriptors.
const MAX_TRANSFERS: usize = 4;
/// How a cancelled transfer is answered.
const CANCELLED: &str = "transfer cancelled";

pub(super) fn text(err: impl std::fmt::Display) -> String {
    err.to_string()
}

/// A task's commands, in the order they came. While one runs, the task
/// still takes what follows, so that a `Cancel` acts at once.
pub(super) struct Commands {
    rx: mpsc::Receiver<SftpCommand>,
    /// Taken off `rx` and not yet run, oldest first.
    waiting: VecDeque<SftpCommand>,
}

impl Commands {
    pub(super) fn new(rx: mpsc::Receiver<SftpCommand>) -> Self {
        Self {
            rx,
            waiting: VecDeque::new(),
        }
    }

    /// The next to run; `None` once every sender is gone.
    pub(super) async fn next(&mut self) -> Option<SftpCommand> {
        match self.waiting.pop_front() {
            Some(cmd) => Some(cmd),
            None => self.rx.recv().await,
        }
    }

    /// Have `cmd` be the next again.
    pub(super) fn put_back(&mut self, cmd: SftpCommand) {
        self.waiting.push_front(cmd);
    }

    /// Run `work` to its end. A `Cancel` that comes meanwhile stops its
    /// transfer, running or waiting; other commands wait their turn.
    pub(super) async fn during<T>(
        &mut self,
        transfers: &Transfers,
        work: impl Future<Output = T>,
    ) -> T {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                done = &mut work => return done,
                Some(cmd) = self.rx.recv() => match cmd {
                    SftpCommand::Cancel { transfer_id } => self.cancel(transfers, transfer_id),
                    cmd => self.waiting.push_back(cmd),
                },
            }
        }
    }

    /// Cancel transfer `id`. One still waiting is answered here, and what is
    /// left in its place does nothing.
    fn cancel(&mut self, transfers: &Transfers, id: u64) {
        transfers.cancel(id);
        for cmd in &mut self.waiting {
            if matches!(cmd, SftpCommand::Download { transfer_id, .. }
                | SftpCommand::Upload { transfer_id, .. } if *transfer_id == id)
            {
                let cancelled = SftpCommand::Cancel { transfer_id: id };
                std::mem::replace(cmd, cancelled).fail(CANCELLED);
            }
        }
    }
}

/// One task's transfers, by id. Each runs on its own tokio task, so
/// `Cancel` and browsing stay responsive, [`MAX_TRANSFERS`] of them at once.
/// Clones share them.
#[derive(Clone, Default)]
pub(super) struct Transfers {
    cancels: Arc<Mutex<HashMap<u64, CancellationToken>>>,
    places: Arc<Mutex<Places>>,
}

impl Transfers {
    /// Run `op` as transfer `id` when it has a place, and answer `reply` with
    /// its result. A cancel drops `op` at whatever it awaits, its turn too:
    /// a stalled server must not hold a cancelled transfer.
    pub(super) fn spawn(
        &self,
        id: u64,
        reply: oneshot::Sender<Result<u64, String>>,
        op: impl Future<Output = Result<u64, String>> + Send + 'static,
    ) {
        let cancel = CancellationToken::new();
        self.lock().insert(id, cancel.clone());
        let transfers = self.clone();
        // Asked for here, not in the task, so that places go by the order of
        // the commands.
        let place = Place::ask(&self.places);
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(CANCELLED.into()),
                result = async {
                    // Held until `op` ends or is dropped.
                    let _place = place.await.map_err(|_| CANCELLED)?;
                    op.await
                } => result,
            };
            transfers.lock().remove(&id);
            let _ = reply.send(result);
        });
    }

    /// Cancel transfer `id`; one that ended, or never started, is left.
    pub(super) fn cancel(&self, id: u64) {
        if let Some(cancel) = self.lock().get(&id) {
            cancel.cancel();
        }
    }

    /// Run `serve` until it ends or `shutdown` fires, which drops it at
    /// whatever it awaits; then cancel every transfer, running or waiting.
    pub(super) async fn serve_until(
        &self,
        shutdown: &CancellationToken,
        serve: impl Future<Output = ()>,
    ) {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {}
            () = serve => {}
        }
        // Those waiting first, so that none takes the place of one stopped
        // here. Dropping its turn cancels it.
        locked(&self.places).waiting.clear();
        self.lock().values().for_each(CancellationToken::cancel);
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<u64, CancellationToken>> {
        locked(&self.cancels)
    }
}

/// The places for running transfers, [`MAX_TRANSFERS`] of them, and the
/// transfers waiting for one.
#[derive(Default)]
struct Places {
    taken: usize,
    /// The one asked for last is last. A freed place goes to it, so that it
    /// does not wait behind a long queue: the transfers of an opened file are
    /// asked for one at a time, whatever was dropped before.
    waiting: Vec<oneshot::Sender<Place>>,
}

/// One running transfer's place, passed on when dropped. `None` once there is
/// nothing to pass on.
struct Place(Option<Arc<Mutex<Places>>>);

impl Place {
    /// A place: at once if one is free, else when this one's turn comes.
    fn ask(places: &Arc<Mutex<Places>>) -> oneshot::Receiver<Self> {
        let (turn, place) = oneshot::channel();
        let mut state = locked(places);
        if state.taken == MAX_TRANSFERS {
            state.waiting.push(turn);
        } else {
            state.taken += 1;
            drop(state);
            let _ = turn.send(Self(Some(Arc::clone(places))));
        }
        place
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let Some(places) = self.0.take() else {
            return;
        };
        loop {
            let mut state = locked(&places);
            let Some(next) = state.waiting.pop() else {
                state.taken -= 1;
                return;
            };
            // Unlocked first: a place nobody takes is dropped, which comes
            // back here.
            drop(state);
            match next.send(Self(Some(Arc::clone(&places)))) {
                Ok(()) => return,
                // That one was cancelled while it waited.
                Err(mut unwanted) => unwanted.0 = None,
            }
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Log an event of `$record`'s transfer under the module it belongs to
/// (doc 16): a local tab's copy would otherwise read as one with a server.
macro_rules! record_event {
    ($record:expr, $level:ident, $($event:tt)+) => {
        if $record.local_copy {
            tracing::$level!(target: "wayterm::sftp::local", $($event)+)
        } else {
            tracing::$level!($($event)+)
        }
    };
}

/// One transfer's log record (doc 16): its start, and how it ended. A
/// record dropped unfinished was cancelled mid-flight, by Cancel or by the
/// task shutting down, which drop the transfer at whatever it awaits.
pub(super) struct TransferRecord {
    direction: &'static str,
    id: u64,
    local: String,
    remote: String,
    started: std::time::Instant,
    finished: bool,
    /// A local tab's copy.
    local_copy: bool,
}

impl TransferRecord {
    /// Log the start of transfer `id` with a server.
    pub(super) fn start(direction: &'static str, id: u64, local: &str, remote: &str) -> Self {
        Self::begin(false, direction, id, local, remote)
    }

    /// Log the start of a local tab's copy, `remote` being the path on the
    /// side the tab browses.
    pub(super) fn start_copy(direction: &'static str, id: u64, local: &str, remote: &str) -> Self {
        Self::begin(true, direction, id, local, remote)
    }

    fn begin(
        local_copy: bool,
        direction: &'static str,
        id: u64,
        local: &str,
        remote: &str,
    ) -> Self {
        let record = Self {
            direction,
            id,
            local: local.to_owned(),
            remote: remote.to_owned(),
            started: std::time::Instant::now(),
            finished: false,
            local_copy,
        };
        record_event!(
            record,
            info,
            transfer_id = id,
            direction = %direction,
            local = %local,
            remote = %remote,
            "transfer started"
        );
        record
    }

    /// Log the result: the byte count of a finished transfer, or a failed
    /// one's error.
    pub(super) fn finish(mut self, result: &Result<u64, String>) {
        self.finished = true;
        let elapsed_ms = self.elapsed_ms();
        match result {
            Ok(bytes) => record_event!(
                self,
                info,
                transfer_id = self.id,
                direction = %self.direction,
                local = %self.local,
                remote = %self.remote,
                bytes,
                elapsed_ms,
                "transfer finished"
            ),
            Err(err) => record_event!(
                self,
                warn,
                transfer_id = self.id,
                direction = %self.direction,
                local = %self.local,
                remote = %self.remote,
                error = %err,
                elapsed_ms,
                "transfer failed"
            ),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

impl Drop for TransferRecord {
    fn drop(&mut self) {
        if !self.finished {
            record_event!(
                self,
                info,
                transfer_id = self.id,
                direction = %self.direction,
                local = %self.local,
                remote = %self.remote,
                elapsed_ms = self.elapsed_ms(),
                "transfer cancelled"
            );
        }
    }
}

/// Open the regular file at `path` to send it. Nothing else is one: a
/// directory would fail at its first read, after the target was created.
/// Non-blocking, since opening a FIFO would otherwise wait for its writer
/// on a thread no cancel reaches.
pub(super) async fn open_source(
    path: &str,
) -> Result<(tokio::fs::File, std::fs::Metadata), String> {
    let file = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .await
        .map_err(text)?;
    let meta = file.metadata().await.map_err(text)?;
    if !meta.is_file() {
        return Err(format!("{path} is not a regular file"));
    }
    Ok((file, meta))
}

/// Copy `src` to `dst` in 32 KiB chunks, reporting progress, until EOF.
/// Returns the byte count.
pub(super) async fn copy_with_progress(
    mut src: impl AsyncRead + Unpin,
    dst: &mut (impl AsyncWrite + Unpin),
    total: u64,
    progress: &mpsc::Sender<Progress>,
) -> Result<u64, String> {
    let mut buf = vec![0u8; TRANSFER_BUF_SIZE];
    let mut transferred = 0u64;
    loop {
        let read = src.read(&mut buf).await.map_err(text)?;
        if read == 0 {
            return Ok(transferred);
        }
        dst.write_all(&buf[..read]).await.map_err(text)?;
        transferred += read as u64;
        let _ = progress.try_send(Progress { transferred, total });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    type Reply = oneshot::Receiver<Result<u64, String>>;

    /// A transfer that never ends by itself.
    fn stuck(transfers: &Transfers, id: u64) -> Reply {
        let (reply, answer) = oneshot::channel();
        transfers.spawn(id, reply, std::future::pending());
        answer
    }

    async fn result_of(answer: Reply) -> Result<u64, String> {
        timeout(Duration::from_secs(5), answer)
            .await
            .expect("the transfer never answered")
            .expect("the transfer ended unanswered")
    }

    #[tokio::test]
    async fn a_cancel_stops_the_transfer_it_names_and_no_other() {
        let transfers = Transfers::default();
        let (first, second) = (stuck(&transfers, 1), stuck(&transfers, 2));
        transfers.cancel(99);
        transfers.cancel(1);
        assert_eq!(result_of(first).await, Err("transfer cancelled".into()));
        assert!(transfers.lock().contains_key(&2), "another one was stopped");
        assert!(!transfers.lock().contains_key(&1), "a finished one is kept");
        transfers.cancel(2);
        assert!(result_of(second).await.is_err());
    }

    #[tokio::test]
    async fn a_finished_transfer_answers_and_is_forgotten() {
        let transfers = Transfers::default();
        let (reply, answer) = oneshot::channel();
        transfers.spawn(7, reply, async { Ok(42) });
        assert_eq!(result_of(answer).await, Ok(42));
        assert!(transfers.lock().is_empty());
    }

    #[tokio::test]
    async fn the_end_of_serving_cancels_every_transfer() {
        for shut_down in [false, true] {
            let transfers = Transfers::default();
            let (first, second) = (stuck(&transfers, 1), stuck(&transfers, 2));
            let shutdown = CancellationToken::new();
            if shut_down {
                shutdown.cancel();
                let serving = transfers.serve_until(&shutdown, std::future::pending());
                timeout(Duration::from_secs(5), serving)
                    .await
                    .expect("a shutdown did not end the serving");
            } else {
                transfers.serve_until(&shutdown, async {}).await;
            }
            assert!(result_of(first).await.is_err());
            assert!(result_of(second).await.is_err());
        }
    }

    /// A writer whose writes never complete, like a stalled server.
    struct StalledWriter;

    impl AsyncWrite for StalledWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Pending
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    #[tokio::test]
    async fn a_cancel_interrupts_a_stalled_write() {
        let transfers = Transfers::default();
        let (progress, _keep) = mpsc::channel(4);
        let (reply, answer) = oneshot::channel();
        transfers.spawn(1, reply, async move {
            copy_with_progress(&b"data"[..], &mut StalledWriter, 4, &progress).await
        });
        tokio::task::yield_now().await;
        transfers.cancel(1);
        assert_eq!(result_of(answer).await, Err("transfer cancelled".into()));
    }

    /// The captured line holding `message`, if any.
    fn line<'a>(output: &'a str, message: &str) -> Option<&'a str> {
        output.lines().find(|line| line.contains(message))
    }

    #[test]
    fn a_finished_transfer_logs_its_start_and_its_byte_count() {
        let (buffer, guard) = crate::logging::tests::capture(None);
        TransferRecord::start("download", 7, "/local/a.txt", "/remote/a.txt").finish(&Ok(42));
        drop(guard);
        let output = buffer.contents();

        let started = line(&output, "transfer started").expect("no start line");
        let finished = line(&output, "transfer finished").expect("no finish line");
        for line in [started, finished] {
            assert!(line.contains("INFO"), "{line}");
            assert!(line.contains("transfer_id=7"), "{line}");
            assert!(line.contains("direction=download"), "{line}");
            assert!(line.contains("local=/local/a.txt"), "{line}");
            assert!(line.contains("remote=/remote/a.txt"), "{line}");
        }
        assert!(finished.contains("bytes=42"), "{finished}");
        assert!(finished.contains("elapsed_ms="), "{finished}");
        assert!(line(&output, "transfer cancelled").is_none(), "{output}");
    }

    #[test]
    fn a_failed_transfer_logs_its_error_as_a_warning() {
        let (buffer, guard) = crate::logging::tests::capture(None);
        TransferRecord::start("upload", 8, "/local/b.txt", "/remote/b.txt")
            .finish(&Err("disk full".into()));
        drop(guard);
        let output = buffer.contents();

        let failed = line(&output, "transfer failed").expect("no failure line");
        assert!(failed.contains("WARN"), "{failed}");
        assert!(failed.contains("disk full"), "{failed}");
        assert!(failed.contains("transfer_id=8"), "{failed}");
        assert!(line(&output, "transfer cancelled").is_none(), "{output}");
    }

    #[test]
    fn a_newline_in_a_remote_path_or_error_does_not_start_a_log_line() {
        let (buffer, guard) = crate::logging::tests::capture(None);
        TransferRecord::start("download", 9, "/local/c.txt", "/remote/c\nforged")
            .finish(&Err("no such file: c\r\nforged".into()));
        drop(guard);
        let output = buffer.contents();

        assert_eq!(output.lines().count(), 2, "{output}");
        assert!(output.contains(r"remote=/remote/c\nforged"), "{output}");
        let failed = line(&output, "transfer failed").expect("no failure line");
        assert!(
            failed.contains(r"error=no such file: c\r\nforged"),
            "{failed}"
        );
    }

    #[test]
    fn a_record_dropped_unfinished_logs_a_cancel() {
        let (buffer, guard) = crate::logging::tests::capture(None);
        drop(TransferRecord::start(
            "download",
            9,
            "/local/c.txt",
            "/remote/c.txt",
        ));
        drop(guard);
        let output = buffer.contents();

        let cancelled = line(&output, "transfer cancelled").expect("no cancel line");
        assert!(cancelled.contains("transfer_id=9"), "{cancelled}");
        assert!(cancelled.contains("local=/local/c.txt"), "{cancelled}");
        assert!(cancelled.contains("remote=/remote/c.txt"), "{cancelled}");
        assert!(cancelled.contains("elapsed_ms="), "{cancelled}");
    }

    /// A Cancel drops the spawned transfer, and with it the record.
    #[tokio::test]
    async fn a_cancelled_transfer_logs_its_start_and_its_cancel() {
        let (buffer, guard) = crate::logging::tests::capture(None);
        let transfers = Transfers::default();
        let (reply, answer) = oneshot::channel();
        transfers.spawn(3, reply, async {
            let _record = TransferRecord::start("upload", 3, "/local/d.txt", "/remote/d.txt");
            std::future::pending::<Result<u64, String>>().await
        });
        while !buffer.contents().contains("transfer started") {
            tokio::task::yield_now().await;
        }
        transfers.cancel(3);
        assert_eq!(result_of(answer).await, Err("transfer cancelled".into()));
        drop(guard);
        let output = buffer.contents();

        let started = output.find("transfer started").expect("no start line");
        let cancelled = output.find("transfer cancelled").expect("no cancel line");
        assert!(started < cancelled, "{output}");
        let cancelled = line(&output, "transfer cancelled").unwrap();
        assert!(cancelled.contains("transfer_id=3"), "{cancelled}");
    }

    /// The id of the next transfer to start.
    async fn next_start(starts: &mut mpsc::UnboundedReceiver<u64>) -> u64 {
        let start = timeout(Duration::from_secs(5), starts.recv()).await;
        start.expect("no start").unwrap()
    }

    /// Each transfer says when it starts and runs until its `end` is sent.
    #[tokio::test]
    async fn a_few_transfers_run_at_once_and_the_newest_goes_next() {
        let transfers = Transfers::default();
        let (started, mut starts) = mpsc::unbounded_channel();
        let mut ends = Vec::new();
        let mut answers = Vec::new();
        for id in 0..100 {
            let (end, ended) = oneshot::channel::<()>();
            let (reply, answer) = oneshot::channel();
            let started = started.clone();
            transfers.spawn(id, reply, async move {
                started.send(id).unwrap();
                ended.await.map(|()| id).map_err(text)
            });
            ends.push(Some(end));
            answers.push(Some(answer));
        }
        let mut running = Vec::new();
        for _ in 0..MAX_TRANSFERS {
            running.push(next_start(&mut starts).await);
        }
        tokio::task::yield_now().await;
        assert!(
            starts.try_recv().is_err(),
            "more than {MAX_TRANSFERS} transfers ran at once"
        );
        running.sort_unstable();
        assert_eq!(running, [0, 1, 2, 3]);

        // One that waits is cancelled like any other, and never starts.
        transfers.cancel(98);
        let cancelled = result_of(answers[98].take().unwrap()).await;
        assert_eq!(cancelled, Err("transfer cancelled".into()));

        // Each place that frees goes to the newest still waiting, so what
        // was asked for last does not wait behind a long queue.
        for (ending, next) in [(0, 99), (1, 97), (99, 96)] {
            ends[ending].take().unwrap().send(()).unwrap();
            let done = result_of(answers[ending].take().unwrap()).await;
            assert_eq!(done, Ok(ending as u64));
            assert_eq!(next_start(&mut starts).await, next, "after {ending}");
        }
        tokio::task::yield_now().await;
        assert!(starts.try_recv().is_err(), "more than {MAX_TRANSFERS} ran");

        // The end of serving answers the ones still waiting, too.
        transfers
            .serve_until(&CancellationToken::new(), async {})
            .await;
        for answer in answers.into_iter().flatten() {
            assert_eq!(result_of(answer).await, Err("transfer cancelled".into()));
        }
        assert!(starts.try_recv().is_err(), "a waiting one started");
    }

    #[tokio::test]
    async fn only_a_regular_file_is_a_source() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("notes.txt");
        std::fs::write(&file, b"four").unwrap();
        let (_, meta) = open_source(&file.to_string_lossy()).await.expect("a file");
        assert_eq!(meta.len(), 4);

        let dir = tmp.path().to_string_lossy().into_owned();
        let err = open_source(&dir).await.expect_err("a directory opened");
        assert_eq!(err, format!("{dir} is not a regular file"));

        // A pipe nobody writes to: the open must not wait for a writer.
        let pipe = tmp.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.expect("mkfifo").success());
        let opened = timeout(Duration::from_secs(5), open_source(&pipe.to_string_lossy()))
            .await
            .expect("opening a pipe waited for its writer");
        assert!(opened.is_err(), "a pipe opened as a file");
    }
}
