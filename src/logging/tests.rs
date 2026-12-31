use super::*;

use std::io::Write as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::Arc;

/// A `MakeWriter` over a shared in-memory buffer.
#[derive(Clone, Default)]
pub(crate) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    /// Everything written so far, as text.
    pub(crate) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Record this thread's events, until the guard drops, in a buffer,
/// through the production subscriber and filter built from `directives` as
/// `WAYTERM_LOG` would give them.
pub(crate) fn capture(directives: Option<&str>) -> (LogBuffer, tracing::subscriber::DefaultGuard) {
    // With one subscriber registered, tracing asks only the calling
    // thread's whether a log call is enabled, and caches the answer for the
    // process: a parallel test without a subscriber would turn the call off
    // here too. A second one, never dropped, makes it ask all of them.
    static SECOND: OnceLock<tracing::Dispatch> = OnceLock::new();
    SECOND.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));

    let buffer = LogBuffer::default();
    let (filter, _) = filter_for(directives);
    let guard =
        tracing::subscriber::set_default(subscriber(filter, buffer.clone(), None::<LogBuffer>));
    (buffer, guard)
}

const TARGET: &str = "wayterm::logging::tests";

fn line_with<'a>(output: &'a str, message: &str) -> Option<&'a str> {
    output.lines().find(|line| line.contains(message))
}

#[test]
fn events_are_plain_utc_lines_with_level_target_and_message() {
    let (buffer, guard) = capture(None);
    tracing::info!("an info event");
    tracing::warn!("a warn event");
    tracing::error!("an error event");
    drop(guard);
    let output = buffer.contents();

    for (level, message) in [
        ("INFO", "an info event"),
        ("WARN", "a warn event"),
        ("ERROR", "an error event"),
    ] {
        let line = line_with(&output, message).unwrap_or_else(|| panic!("{message} missing"));
        assert!(line.contains(level), "{line}");
        assert!(line.contains(TARGET), "{line}");
        let stamp = line.split_whitespace().next().unwrap();
        assert!(stamp[..4].bytes().all(|b| b.is_ascii_digit()), "{line}");
        assert!(stamp.ends_with('Z'), "{line}");
    }
    assert!(!output.contains('\x1b'), "{output:?}");
}

/// A log call first reached by a thread with no subscriber, as in a parallel
/// test, is still captured on this one.
#[test]
fn another_thread_cannot_turn_a_captured_call_off() {
    let event = || tracing::warn!("logged by both threads");
    let (buffer, guard) = capture(None);
    std::thread::spawn(event).join().unwrap();
    event();
    drop(guard);

    let output = buffer.contents();
    assert_eq!(
        output.matches("logged by both threads").count(),
        1,
        "{output}"
    );
}

#[test]
fn the_default_filter_drops_debug_and_trace() {
    let (buffer, guard) = capture(None);
    tracing::info!("kept at info");
    tracing::debug!("dropped at debug");
    tracing::trace!("dropped at trace");
    drop(guard);
    let output = buffer.contents();

    assert!(output.contains("kept at info"), "{output}");
    assert!(!output.contains("dropped at debug"), "{output}");
    assert!(!output.contains("dropped at trace"), "{output}");
}

#[test]
fn wayterm_log_directives_set_the_filter() {
    let (buffer, guard) = capture(Some("wayterm=debug"));
    tracing::debug!("debug under wayterm=debug");
    tracing::trace!("trace under wayterm=debug");
    drop(guard);
    let output = buffer.contents();
    assert!(output.contains("debug under wayterm=debug"), "{output}");
    assert!(!output.contains("trace under wayterm=debug"), "{output}");

    let (buffer, guard) = capture(Some("warn"));
    tracing::info!("info under warn");
    tracing::warn!("warn under warn");
    drop(guard);
    let output = buffer.contents();
    assert!(!output.contains("info under warn"), "{output}");
    assert!(output.contains("warn under warn"), "{output}");

    assert!(filter_for(Some("  ")).1.is_none());
    let (buffer, guard) = capture(Some("  "));
    tracing::info!("info under blank");
    tracing::debug!("debug under blank");
    drop(guard);
    let output = buffer.contents();
    assert!(output.contains("info under blank"), "{output}");
    assert!(!output.contains("debug under blank"), "{output}");
}

#[test]
fn an_invalid_wayterm_log_value_warns_and_falls_back_to_info() {
    let (filter, warning) = filter_for(Some("wayterm=loud"));
    let warning = warning.expect("wayterm=loud is rejected");
    assert!(warning.contains(LOG_ENV), "{warning}");
    assert!(warning.contains("wayterm=loud"), "{warning}");

    let buffer = LogBuffer::default();
    let subscriber = subscriber(filter, buffer.clone(), None::<LogBuffer>);
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!("info under the fallback");
        tracing::debug!("debug under the fallback");
    });
    let output = buffer.contents();
    assert!(output.contains("info under the fallback"), "{output}");
    assert!(!output.contains("debug under the fallback"), "{output}");
}

#[test]
fn spaces_in_wayterm_log_are_ignored() {
    let (buffer, guard) = capture(Some("wayterm::x=debug, warn"));
    tracing::warn!("warn under a spaced list");
    tracing::info!("info under a spaced list");
    drop(guard);
    let output = buffer.contents();
    assert!(output.contains("warn under a spaced list"), "{output}");
    assert!(!output.contains("info under a spaced list"), "{output}");

    let (buffer, guard) = capture(Some(" wayterm = debug "));
    tracing::debug!("debug under a spaced pair");
    drop(guard);
    let output = buffer.contents();
    assert!(output.contains("debug under a spaced pair"), "{output}");

    // Nothing but separators is as good as blank.
    let (buffer, guard) = capture(Some(" , "));
    tracing::info!("info under separators");
    drop(guard);
    let output = buffer.contents();
    assert!(output.contains("info under separators"), "{output}");
}

#[test]
fn an_unknown_word_in_wayterm_log_warns_and_falls_back_to_info() {
    for value in ["warning", "wayterm::x=debug,eror"] {
        let warning = filter_for(Some(value)).1.expect(value);
        assert!(warning.contains(LOG_ENV), "{warning}");
        assert!(warning.contains(value), "{warning}");
        let (buffer, guard) = capture(Some(value));
        tracing::info!("info under the fallback");
        tracing::debug!("debug under the fallback");
        drop(guard);
        let output = buffer.contents();
        assert!(output.contains("info under the fallback"), "{output}");
        assert!(!output.contains("debug under the fallback"), "{output}");
    }
    for value in ["DEBUG", "off", "3", "wayterm", "wayterm::sftp,warn"] {
        assert_eq!(filter_for(Some(value)).1, None, "{value}");
    }
}

#[test]
fn only_wayterm_targets_are_recorded() {
    let (buffer, guard) = capture(Some("trace"));
    tracing::error!(target: "zbus", "a dependency's event");
    tracing::error!(target: "wayterm::x", "an own event");
    drop(guard);
    let output = buffer.contents();

    assert!(!output.contains("a dependency's event"), "{output}");
    assert!(output.contains("an own event"), "{output}");
}

/// Text that would start a forged line, then every other kind of
/// character that is escaped.
const HOSTILE: &str = "x\n2026-01-01T00:00:00Z  INFO wayterm: forged\r\t\x1b[2K\x07\u{9b}\
                       \u{2028}\u{2029}\u{202e}\u{2066}\u{200f}\u{61c}y";
const HOSTILE_ESCAPED: &str = "x\\n2026-01-01T00:00:00Z  INFO wayterm: forged\\r\\t\\u{1b}[2K\
                               \\u{7}\\u{9b}\\u{2028}\\u{2029}\\u{202e}\\u{2066}\\u{200f}\
                               \\u{61c}y";

/// Log one event through the production subscriber and return what the
/// console and the file got.
fn log_to_both(event: impl FnOnce()) -> [String; 2] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wayterm.log");
    let console = LogBuffer::default();
    let (writer, worker) = open_file_sink(Some(&path)).expect("the log file opens");
    let subscriber = subscriber(filter_for(None).0, console.clone(), Some(writer));
    tracing::subscriber::with_default(subscriber, event);
    drop(worker);
    [console.contents(), std::fs::read_to_string(&path).unwrap()]
}

fn assert_one_escaped_line(output: &str, expected: &str) {
    let line = output.strip_suffix('\n').expect("the line ends");
    assert!(!line.contains(needs_escape), "{line:?}");
    assert!(line.ends_with(expected), "{line}");
}

#[test]
fn control_characters_cannot_leave_their_line() {
    let error = io::Error::other(HOSTILE);
    // tracing-subscriber escapes these two in a message before us.
    let message = HOSTILE_ESCAPED
        .replace(r"\u{1b}", r"\x1b")
        .replace(r"\u{7}", r"\x07");
    for output in log_to_both(|| {
        let span = tracing::info_span!("transfer", remote = %HOSTILE);
        let _entered = span.enter();
        tracing::warn!(remote = %HOSTILE, error = %error, "failed: {HOSTILE}");
    }) {
        assert_one_escaped_line(
            &output,
            &format!(
                "transfer{{remote={HOSTILE_ESCAPED}}}: {TARGET}: failed: {message} \
                 remote={HOSTILE_ESCAPED} error={HOSTILE_ESCAPED}"
            ),
        );
    }
}

#[test]
fn escaping_leaves_other_text_and_debug_escapes_alone() {
    for output in log_to_both(|| {
        tracing::info!(debug = ?"a\nb", display = %"C:\\new \"ü\" 日本 🦀", "kept");
    }) {
        assert_one_escaped_line(
            &output,
            "kept debug=\"a\\nb\" display=C:\\new \"ü\" 日本 🦀",
        );
    }
}

#[test]
fn a_multi_line_panic_is_logged_as_one_line() {
    let payload: Box<dyn Any + Send> = Box::new(String::from("left: 1\nright: 2"));
    let record = describe_panic(payload.as_ref(), None);
    for output in log_to_both(|| tracing::error!("{record}")) {
        assert_one_escaped_line(&output, "left: 1\\nright: 2 (payload type: String)");
    }
}

#[test]
fn the_log_path_follows_xdg_state_home_then_home() {
    let os = |s: &str| Some(OsString::from(s));
    assert_eq!(
        log_path_from(os("/state"), os("/home/u")),
        Some(PathBuf::from("/state/wayterm/logs/wayterm.log"))
    );
    assert_eq!(
        log_path_from(None, os("/home/u")),
        Some(PathBuf::from(
            "/home/u/.local/state/wayterm/logs/wayterm.log"
        ))
    );
    assert_eq!(
        log_path_from(os(""), os("/home/u")),
        Some(PathBuf::from(
            "/home/u/.local/state/wayterm/logs/wayterm.log"
        ))
    );
    assert_eq!(log_path_from(None, None), None);
    assert_eq!(log_path_from(os(""), os("")), None);
}

fn log_once_to_file(path: &Path, message: &str) {
    let (writer, worker) = open_file_sink(Some(path)).expect("the log file opens");
    let subscriber = subscriber(filter_for(None).0, LogBuffer::default(), Some(writer));
    tracing::subscriber::with_default(subscriber, || tracing::info!("{message}"));
    // Dropping the worker writes out what it holds.
    drop(worker);
}

#[test]
fn the_log_file_is_private_and_appended_to() {
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state/wayterm/logs/wayterm.log");

    log_once_to_file(&path, "the first run");
    let contents = std::fs::read_to_string(&path).unwrap();
    let line = line_with(&contents, "the first run").expect("the line is in the file");
    assert!(line.contains("INFO"), "{line}");
    assert!(line.contains(TARGET), "{line}");
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    assert_eq!(mode(&path), 0o600);

    log_once_to_file(&path, "the second run");
    let contents = std::fs::read_to_string(&path).unwrap();
    assert!(contents.contains("the first run"), "{contents}");
    assert!(contents.contains("the second run"), "{contents}");
}

#[test]
fn an_unopenable_log_file_falls_back_to_stderr_only() {
    let dir = tempfile::tempdir().unwrap();

    let blocker = dir.path().join("not-a-dir");
    std::fs::File::create(&blocker)
        .unwrap()
        .write_all(b"x")
        .unwrap();
    let under_file = blocker.join("logs/wayterm.log");
    assert!(open_log_file(&under_file).is_err());
    assert!(open_file_sink(Some(&under_file)).is_none());

    // Root ignores directory modes. A file this process created is owned
    // by its effective uid, which reads it without `unsafe` libc calls.
    if std::fs::metadata(&blocker).unwrap().uid() != 0 {
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let under_locked = locked.join("wayterm/logs/wayterm.log");
        let opened = open_log_file(&under_locked).is_err();
        let sink = open_file_sink(Some(&under_locked)).is_none();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(opened);
        assert!(sink);
    }

    assert!(open_file_sink(None).is_none());

    let buffer = LogBuffer::default();
    let subscriber = subscriber(filter_for(None).0, buffer.clone(), None::<LogBuffer>);
    tracing::subscriber::with_default(subscriber, || tracing::info!("console only"));
    assert!(buffer.contents().contains("console only"));
}

#[test]
fn init_installs_once_and_later_calls_change_nothing() {
    // This installs the process-global subscriber and panic hook for the
    // test binary, on purpose, pointed at a buffer and a temp file; the
    // first call wins, so the closing `init()` never touches the real
    // state directory.
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a/wayterm.log");
    let b = dir.path().join("b/wayterm.log");
    let console = LogBuffer::default();

    init_with(console.clone(), Some(&a), None);
    init_with(LogBuffer::default(), Some(&b), Some("trace"));
    init();

    assert!(a.exists());
    assert!(!b.exists());
    let output = console.contents();
    assert_eq!(
        output
            .lines()
            .filter(|line| line.contains("logging initialized"))
            .count(),
        1,
        "{output}"
    );
}

/// A panic glib catches on the main thread must not end file logging: the
/// panic's line and a later line both land in the file, in that order. Runs
/// in a child process of the test binary so the real global subscriber and
/// panic hook are installed once on the thread that panics, without racing
/// the parallel tests of this process.
#[test]
fn a_caught_main_thread_panic_keeps_the_file_logging() {
    const CHILD_ENV: &str = "WAYTERM_CAUGHT_PANIC_TEST_CHILD";
    const NAME: &str = "a_caught_main_thread_panic_keeps_the_file_logging";
    if std::env::var_os(CHILD_ENV).is_some() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wayterm.log");
        let console = LogBuffer::default();
        init_with(console.clone(), Some(&path), None);

        // glib's main-context future runner catches a panic and keeps going.
        for round in 1..=2 {
            let message = format!("panic {round} caught by the main context");
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                panic!("{message}");
            }));
            assert!(caught.is_err());
            tracing::info!("logged after caught panic {round}");
        }
        flush();

        let contents = std::fs::read_to_string(&path).unwrap();
        let mut last = 0;
        for needle in [
            "panic 1 caught by the main context",
            "logged after caught panic 1",
            "panic 2 caught by the main context",
            "logged after caught panic 2",
        ] {
            let at = contents
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} missing from the file:\n{contents}"));
            assert!(at >= last, "lines out of order:\n{contents}");
            last = at + needle.len();
        }

        // `flush()` itself still ends file logging for good.
        tracing::info!("logged after shutdown flush");
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        return;
    }

    let full_name = format!("logging::tests::{NAME}");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([&full_name, "--exact"])
        .env(CHILD_ENV, "1")
        .output()
        .expect("the child test process runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "child test failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
}

#[test]
fn a_panic_is_described_by_location_payload_type_and_message() {
    let here = Location::caller();
    let text: Box<dyn Any + Send> = Box::new("a str message");
    let owned: Box<dyn Any + Send> = Box::new(String::from("a String message"));
    let other: Box<dyn Any + Send> = Box::new(42_u32);

    let record = describe_panic(text.as_ref(), Some(here));
    assert!(record.contains("a str message"), "{record}");
    assert!(record.contains(file!()), "{record}");
    assert!(record.contains(&format!(":{}:", here.line())), "{record}");
    assert!(record.contains("(payload type: &str)"), "{record}");

    let record = describe_panic(owned.as_ref(), Some(here));
    assert!(record.contains("a String message"), "{record}");
    assert!(record.contains("(payload type: String)"), "{record}");

    let record = describe_panic(other.as_ref(), None);
    assert!(record.contains("unknown location"), "{record}");
    assert!(record.contains("unknown type"), "{record}");
}
