//! Application diagnostics logging (doc 16): plain lines to stderr and to
//! an owner-only log file under the XDG state directory, filtered by
//! `WAYTERM_LOG`, plus a panic hook that records the panic before the
//! default report.

use std::any::Any;
use std::ffi::OsString;
use std::fmt;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock, TryLockError};
use std::thread::ThreadId;

use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{EnvFilter, LevelFilter, Targets};
use tracing_subscriber::fmt::format::{Format, Writer};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;

/// The env var holding the filter directives.
pub(crate) const LOG_ENV: &str = "WAYTERM_LOG";
const DEFAULT_DIRECTIVES: &str = "info";

static INIT: Once = Once::new();
/// The file sink, so `flush()` can stop it; the hook holds its own handle.
static FILE_SINK: OnceLock<FileLog> = OnceLock::new();
/// The thread that called init: the GTK main thread.
static MAIN_THREAD: OnceLock<ThreadId> = OnceLock::new();

/// Install the process-wide subscriber and panic hook. Only the first call
/// does anything.
pub fn init() {
    init_with(
        std::io::stderr,
        default_log_path().as_deref(),
        std::env::var(LOG_ENV).ok().as_deref(),
    );
}

/// `init()` with its inputs named, so tests never touch the real stderr,
/// state dir or environment.
fn init_with<C>(console: C, path: Option<&Path>, directives: Option<&str>)
where
    C: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    INIT.call_once(|| install(console, path, directives));
}

fn install<C>(console: C, path: Option<&Path>, directives: Option<&str>)
where
    C: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    let (filter, warning) = filter_for(directives);
    if let Some(warning) = warning {
        eprintln!("Wayterm: {warning}");
    }
    let sink = match (path, open_file_sink(path)) {
        (Some(path), Some((writer, guard))) => Some(FileLog {
            inner: Arc::new(FileLogInner {
                path: path.to_path_buf(),
                state: Mutex::new(FileLogState {
                    writer: Some(writer),
                    guard: Some(guard),
                    ended: false,
                }),
            }),
        }),
        _ => None,
    };
    // Not `SubscriberInitExt::init`: that also bridges `log` records into
    // tracing, and dependencies' `log` output (russh's wire-level debug
    // lines) must never reach this log.
    if let Err(err) =
        tracing::subscriber::set_global_default(subscriber(filter, console, sink.clone()))
    {
        eprintln!("Wayterm: cannot install the logger: {err}");
        return;
    }
    let has_file = sink.is_some();
    if let Some(sink) = &sink {
        let _ = FILE_SINK.set(sink.clone());
    }
    let _ = MAIN_THREAD.set(std::thread::current().id());
    install_panic_hook(sink);
    match path {
        Some(path) if has_file => {
            tracing::info!(log_file = %path.display(), "logging initialized")
        }
        _ => tracing::warn!("logging initialized: stderr only, no log file"),
    }
}

/// `$XDG_STATE_HOME/wayterm/logs/wayterm.log` (default
/// `~/.local/state/wayterm/logs/wayterm.log`).
fn default_log_path() -> Option<PathBuf> {
    log_path_from(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

/// The log path from the two variables: an empty one counts as unset, and
/// without either there is no path.
fn log_path_from(xdg_state_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let state = match xdg_state_home.filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(home.filter(|dir| !dir.is_empty())?).join(".local/state"),
    };
    Some(state.join("wayterm/logs/wayterm.log"))
}

/// The filter for `WAYTERM_LOG`'s value, spaces ignored: unset or blank means
/// `info`; an invalid value also means `info`, with a warning saying why.
fn filter_for(directives: Option<&str>) -> (EnvFilter, Option<String>) {
    let default = || EnvFilter::new(DEFAULT_DIRECTIVES);
    let value = directives.unwrap_or_default();
    let parts: Vec<String> = value
        .split(',')
        .map(unspaced)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return (default(), None);
    }
    // `EnvFilter` takes a bare word it does not know for a target and enables
    // it at trace, so a misspelt level would turn everything else off.
    let unknown = parts.iter().find(|part| {
        !part.contains(['=', '['])
            && part.parse::<LevelFilter>().is_err()
            && !part.starts_with("wayterm")
    });
    let parsed = match unknown {
        Some(word) => Err(format!("{word:?} is neither a level nor a Wayterm target")),
        None => EnvFilter::builder()
            .parse(parts.join(","))
            .map_err(|err| err.to_string()),
    };
    match parsed {
        Ok(filter) => (filter, None),
        Err(why) => (
            default(),
            Some(format!(
                "invalid {LOG_ENV} value {value:?} ({why}); using {DEFAULT_DIRECTIVES:?}"
            )),
        ),
    }
}

/// A directive without its spaces. Inside a span filter (`[…]`) they can be
/// part of a value, so there only the ends are trimmed.
fn unspaced(directive: &str) -> String {
    if directive.contains('[') {
        directive.trim().to_owned()
    } else {
        directive.split_whitespace().collect()
    }
}

/// Open `path` for appending, creating it and its directories: the log
/// names hosts and local paths, so like the session store it is owner-only
/// (directories 0700, file 0600).
fn open_log_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
}

/// The non-blocking file writer and its worker, or `None` (said once on
/// stderr) when there is no path or it cannot be opened.
fn open_file_sink(path: Option<&Path>) -> Option<(NonBlocking, WorkerGuard)> {
    let Some(path) = path else {
        eprintln!("Wayterm: no state directory (XDG_STATE_HOME or HOME); logging to stderr only");
        return None;
    };
    match open_log_file(path) {
        Ok(file) => Some(tracing_appender::non_blocking(file)),
        Err(err) => {
            eprintln!(
                "Wayterm: cannot open the log file {}: {err}; logging to stderr only",
                path.display()
            );
            None
        }
    }
}

/// The subscriber `init` installs: `filter`, restricted to Wayterm's own
/// targets, writing lines to `console` and, if given, `file`.
fn subscriber<C, F>(
    filter: EnvFilter,
    console: C,
    file: Option<F>,
) -> impl tracing::Subscriber + Send + Sync + 'static
where
    C: for<'w> MakeWriter<'w> + Send + Sync + 'static,
    F: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    tracing_subscriber::registry()
        .with(filter)
        .with(own_targets())
        .with(lines(console))
        .with(file.map(lines))
}

/// The file layer's `MakeWriter`: asks for the current file writer on every
/// line, so after a main-thread panic's flush-and-reopen later lines go to
/// the new worker without touching the subscriber.
#[derive(Clone)]
struct FileLog {
    inner: Arc<FileLogInner>,
}

struct FileLogInner {
    path: PathBuf,
    state: Mutex<FileLogState>,
}

struct FileLogState {
    writer: Option<NonBlocking>,
    guard: Option<WorkerGuard>,
    /// Set by `flush()` when file logging ends for the run.
    ended: bool,
}

/// One line's file writer: a clone of the current `NonBlocking` taken with
/// no lock held while writing, or a sink when file logging has stopped.
struct FileLogLine(Option<NonBlocking>);

impl io::Write for FileLogLine {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.0 {
            Some(writer) => writer.write(buf),
            None => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for FileLog {
    type Writer = FileLogLine;

    fn make_writer(&'a self) -> Self::Writer {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        FileLogLine(state.writer.clone())
    }
}

/// Only events from Wayterm's own targets (`wayterm::…`) are recorded,
/// whatever `WAYTERM_LOG` says: dependencies that use `tracing` (zbus,
/// under the keyring) trace whole D-Bus messages, and a Secret Service
/// reply must never reach the log.
fn own_targets() -> Targets {
    Targets::new().with_target("wayterm", LevelFilter::TRACE)
}

/// Plain UTF-8 lines, one per event: RFC 3339 UTC timestamp, level, target,
/// message.
fn lines<S, W>(writer: W) -> impl Layer<S> + Send + Sync + 'static
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_ansi(false)
        .event_format(EscapedLine(Format::default()))
}

/// The default format with [`needs_escape`] characters escaped: an event is
/// one line, whatever text a server put in its message, fields or spans.
struct EscapedLine(Format);

impl<S, N> FormatEvent<S, N> for EscapedLine
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> fmt::Result {
        let mut line = String::new();
        self.0.format_event(ctx, Writer::new(&mut line), event)?;
        for ch in line.strip_suffix('\n').unwrap_or(&line).chars() {
            if needs_escape(ch) {
                write!(writer, "{}", ch.escape_default())?;
            } else {
                writer.write_char(ch)?;
            }
        }
        writeln!(writer)
    }
}

/// Characters that can end a line, drive a terminal or reorder the text
/// around them: controls, the Unicode line separators and the bidi controls.
fn needs_escape(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{61c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// One line describing a panic: where, what it said, and the payload's
/// type.
fn describe_panic(payload: &(dyn Any + Send), location: Option<&Location<'_>>) -> String {
    let location = location.map_or_else(
        || "unknown location".to_owned(),
        |at| format!("{}:{}:{}", at.file(), at.line(), at.column()),
    );
    let (message, kind) = if let Some(message) = payload.downcast_ref::<&str>() {
        (*message, "&str")
    } else if let Some(message) = payload.downcast_ref::<String>() {
        (message.as_str(), "String")
    } else {
        ("Box<dyn Any>", "unknown type")
    };
    format!("panic at {location}: {message} (payload type: {kind})")
}

fn panic_record(info: &std::panic::PanicHookInfo<'_>) -> String {
    describe_panic(info.payload(), info.location())
}

/// Record every panic in the log, then hand it to the previous hook.
fn install_panic_hook(sink: Option<FileLog>) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        tracing::error!(
            thread = thread.name().unwrap_or("<unnamed>"),
            "{}",
            panic_record(info)
        );
        // A panic on the GTK main thread may end the process (it unwinds
        // out of main or aborts at the FFI boundary) or be caught by glib
        // in a main-context future and run on. Flush so this line is on
        // disk either way, and put a fresh writer on the same file in
        // place so logging goes on to the file after a caught panic.
        if MAIN_THREAD.get() == Some(&thread.id()) {
            flush_for_main_panic(sink.as_ref());
        }
        previous(info);
    }));
}

/// Lock `inner` without waiting on a lock a panicking thread could still
/// hold: try briefly for another thread's momentary swap, then give up.
fn try_file_state(inner: &FileLogInner) -> Option<MutexGuard<'_, FileLogState>> {
    for _ in 0..100 {
        match inner.state.try_lock() {
            Ok(state) => return Some(state),
            Err(TryLockError::WouldBlock) => std::thread::yield_now(),
            Err(TryLockError::Poisoned(err)) => return Some(err.into_inner()),
        }
    }
    None
}

/// Flush the file for a main-thread panic and put a new writer on the same
/// file in place, unless `flush()` has ended file logging. The state lock
/// is never held while a guard is dropped.
fn flush_for_main_panic(sink: Option<&FileLog>) {
    let Some(sink) = sink else { return };
    let (old_guard, old_writer) = {
        let mut state = match try_file_state(&sink.inner) {
            Some(state) if !state.ended => state,
            _ => return,
        };
        (state.guard.take(), state.writer.take())
    };
    drop(old_writer);
    // Dropping the guard waits for its worker to write and flush what it
    // holds, the panic's line among them, before it stops.
    drop(old_guard);

    let reopened = open_file_sink(Some(&sink.inner.path));
    if let Some(mut state) = try_file_state(&sink.inner) {
        if !state.ended
            && let Some((writer, guard)) = reopened
        {
            state.writer = Some(writer);
            state.guard = Some(guard);
            return;
        }
        state.ended = true;
        state.writer = None;
    }
    // Otherwise `reopened`, if any, drops here and stops its new worker.
}

/// Write out what the file writer holds and stop it: file logging ends
/// here, stderr logging goes on. Calling it again does nothing.
pub(crate) fn flush() {
    let Some(sink) = FILE_SINK.get() else { return };
    let (guard, writer) = {
        let mut state = sink.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.ended = true;
        (state.guard.take(), state.writer.take())
    };
    drop(writer);
    drop(guard);
}

#[cfg(test)]
pub(crate) mod tests;
