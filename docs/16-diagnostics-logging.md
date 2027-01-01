# Diagnostics Logging

What Wayterm records about its own run, where the record goes, and how to
turn it up: a log file and stderr, fed by `tracing` events from the
modules' own call sites. It is a diagnostics log for the person running
Wayterm, not a session transcript: terminal contents are never part of it.

Code: `src/logging.rs` (the subsystem, tests in `logging/tests.rs`); the
call sites are listed in §What is logged.

## Where it goes

Every event goes to two places, as one plain UTF-8 line each, without
color codes:

- **stderr**, where Wayterm's diagnostics went, as `eprintln!` lines,
  before this log existed;
- **the log file**, `$XDG_STATE_HOME/wayterm/logs/wayterm.log` (default
  `~/.local/state/wayterm/logs/`; an empty `XDG_STATE_HOME` counts as
  unset). The file is appended to, never truncated. Missing directories
  are created with mode 0700 and the file with 0600: the log names hosts
  and local paths, like the session store (doc 09 §Database).

A line holds a UTC timestamp (RFC 3339, ending in `Z`), the level, the
target — the module that logged — and the message with its fields:

```
2026-11-12T09:14:03.512345Z  INFO wayterm::transport::supervisor: connecting host=example.com port=22 session=7
```

Messages and fields can hold text a server chose: a remote path, an error
message. So the formatter (`EscapedLine`) escapes, in the whole line and
for both outputs, every control character (newline, carriage return, tab
and ESC among them), the Unicode line and paragraph separators, and the
bidirectional controls. They appear as in a Rust string literal: `\n`,
`\r`, `\u{1b}` (`\x1b` in a message, where `tracing_subscriber` escapes it
first). No such text can start a line of its own, drive the terminal
that shows the log, or reorder the text around it. No call site has to
escape anything.

## Filter

`WAYTERM_LOG` holds the filter, in `tracing_subscriber::EnvFilter`
directive syntax: a bare level (`debug`), or comma-separated
`target=level` pairs (`wayterm::sftp=debug,warn`). Levels are `error`,
`warn`, `info`, `debug`, `trace`. Spaces are ignored, except inside a span
filter (`[…]`).

- Unset or blank: `info`.
- A value that does not parse (`wayterm=loud`), or with a bare word that is
  neither a level nor a `wayterm` target (`warning`): `info`, and one
  warning on stderr naming the value.
- `filter_for` resolves the value, so the tests drive the function
  production uses.

Whatever the filter says, only Wayterm's own events (targets under
`wayterm`) are recorded. Dependencies that use `tracing` are left out on
purpose: zbus, under the keyring, traces whole D-Bus messages, and a
Secret Service reply must never reach a log (doc 05). For the same reason
the `log` bridge is not installed, so russh's wire-level `log` output is
not captured either.

## What is logged

| Module | Events |
|---|---|
| `logging` | the init result: the log file in use, or that logging is stderr only |
| `app` | start (with the version) and shutdown; the custom-hotkey load report (doc 11 §Persistence); a tray that failed to start, with no session bus (doc 03 §Tray) |
| `store::db` | the store opened, with how long it took; the schema ready, with its time and whether the seed ran (doc 09 §Database); a store that failed to open; a settings row that could not be read |
| `transport::supervisor` | a dial starting and how it ended (connected, or the connect error); a pooled connection found closed and evicted; the last consumer's release and the disconnect that follows; the supervisor going away (doc 04 §Connection supervisor) |
| `transport::connection` | authentication succeeding, failing (with the chain's reason) or being cancelled; a rejected host key or host certificate; a disconnect |
| `transport::reconnect` | each backoff wait and attempt of a reconnect run, and how the run ended (doc 03 §Reconnect) |
| `transport::hostkey` | the reason a host key was rejected (doc 04 §Host key verification) |
| `transport::credentials` | a keyring or Bitwarden lookup that failed: the provider consulted, the session's id and the failure, never the item or what a lookup returned (doc 05 §Credential sources); a keyring entry that was not deleted with its session (doc 05 §Saving and deleting) |
| `transport::jump` | a dial through a jump host starting and how it ended; the fall back to `ssh -W` (doc 04 §Jump hosts) |
| `transport::forward` | a rule's listener starting and stopping; a bind or a channel open that failed; a rule skipped for its kind (doc 04 §Port forwarding) |
| `sftp::task`, `sftp::local`, `sftp::transfer` | an SFTP session opened or failing to open; each upload and download (a local tab's copies under `sftp::local`) starting, finishing (bytes, duration), failing (error, duration) or being cancelled, with its local and remote path (one cancelled before its turn never starts and leaves no line, doc 07 §Transfers) |
| `terminal::factory` | Ghostty asked for and VTE built instead (doc 02 §Backend selection) |
| `terminal::options` | a color row that is not `#rrggbb`, with its key and value; a blank row is unset, not logged (doc 02 §View options) |
| `terminal::ghostty` | a program's clipboard write that was dropped, with its size and never its contents; a link refused or failing to open, without the URI; a color scheme the engine refused (doc 02 §GhosttyBackend) |
| `ui::appearance` | a scheme row (`default_color_scheme`, `vte.color_scheme`, `ghostty.color_scheme`) naming no scheme, with its key and value, and a session's override naming none, with the session's id and value, when its terminal is set up (doc 02 §Color schemes); the desktop's light/dark preference changing; no session bus, settings portal or theme directory watch to follow, and a GTK that cannot take the window's theme variant (doc 13 §Window theme) |
| `ui::main_window`, `ui::icons`, `ui::tray` | a session that failed to load, tunnel rules or SFTP columns that failed to save; shortcuts with no action behind them (doc 11 §Handlers); built-in icons or the tray pixmap that failed to load; no tray watcher or host to show the icon, and the watcher leaving (doc 03 §Tray) |
| `ui::tabs` | a saved tab list that could not be read or saved, and a saved tab whose session is gone or could not be read (doc 03 §Restoring tabs); a session that could not be read again for a new connect (doc 03 §Connect flow); an SSH connect attempt dropped because it was cancelled, superseded or its tab closed (doc 04 §Connect timeout); reconnect or disconnect on a tab with no live transport; an accepted host key that was not saved to its session; an RDP certificate's trust that was not recorded, and an RDP window that cannot be resized (doc 08 §RDP); a notice's "don't show again" that failed to save; a tab bar without a tab strip |
| `ui::dialogs::host_picker` | sessions that failed to list or load for New Tab |
| `ui::dialogs::session` | a secret that was not stored in or removed from the keyring on OK, with the session's id (doc 05 §Saving and deleting) |
| `ui::panels` | the session tree or the macros failing to load; a tree change — a move, an edit, a delete — that failed |
| `ui::settings` | a settings row that failed to save, with its key; reminders that failed to clear; a hotkey that failed to reset or rebind, with its action and chord, and a captured key GDK cannot name; the first-run import check failing; a file dialog that failed |

Connection events carry the host, the port and the session's id: the
`sessions` row id its credentials are looked up under, or `_live_connect`
without a saved session (doc 05 §Session identity). Forward events carry
the rule's index in the session's list, and UI events the settings key,
session id or hotkey action they are about. Failures are warnings or
errors with the protocol's or the store's own message; routine steps are
`info`, as are start-up fallbacks Wayterm carries on from (no tray, no
settings portal); `debug` adds pool reuse, lost dial races, each
forwarded connection, the scheme each terminal is given (with the backend,
the session's id and the system theme), each re-application of the
schemes, and each reload of the user stylesheet.

**Never logged:** passwords, passphrases, keyboard-interactive answers,
keyring contents, Bitwarden item names, private keys, host-key material,
certificate fingerprints, RDP stdin, or anything else from the credential
chain (doc 05); user names; server banners; terminal input and output,
which covers tab titles, link URIs and a program's clipboard writes. The
authentication chain's failure reasons name the method and never contain a
credential (doc 04 §Authentication).

## Lifecycle

`logging::init()` is the module's one public function. `app::run` calls it
first, on the GTK main thread, before the tokio runtime and the window
exist (doc 01 §Threading model). Logging from any thread is then safe:
an event is formatted on the thread that logs, written to stderr there as
an `eprintln!` was, and handed to the file's writer thread through
`tracing_appender::non_blocking`, so no call site waits on the disk,
holds a lock across an `.await`, or needs a channel of its own.

- **Idempotent.** The first call installs the process-wide subscriber and
  the panic hook; later calls do nothing.
- **Never fails startup.** If the log file cannot be created — no
  `XDG_STATE_HOME` or `HOME`, a read-only directory — one line on stderr
  says so and logging goes to stderr only.
- **Flush.** A main-thread panic drops and replaces the file writer's
  guard (§Panic hook). `app::run` logs the shutdown and then calls
  `logging::flush`, which drops the guard and ends file logging for good,
  writing out whatever is still queued before the process exits.

## Panic hook

`init` wraps the panic hook that was installed before it. A panic is
logged as one `error` event — its location, message and payload type
(`describe_panic`), with the panicking thread's name — and then the
previous hook runs, so the usual message and backtrace still appear on
stderr.

The event is one line like any other, so a multi-line panic message is
escaped in it (§Where it goes). The previous hook's report keeps the
message's line breaks; it is on stderr only.

A panic on the main thread may end the process, by unwinding out of `main`
or by aborting at a GTK callback's FFI boundary, or be caught and run on:
glib catches a panic inside a future spawned on the main context. So for a
main-thread panic the hook also flushes the file before it hands on, and
then puts a new writer on the same file in place of the flushed one. The
panic's line is on disk before the hook returns, and lines logged after a
caught panic still reach the file. Only `flush()` (shutdown) ends file
logging for good; after it, a main-thread panic leaves file logging
stopped. A panic on any other thread (a tokio task's is caught by the
runtime) leaves the writer running.

The file layer asks a shared sink for its writer line by line
(`MakeWriter`), so replacing the writer reaches later lines without
changing the subscriber. The sink's lock is only held to clone or swap
the writer and guard — never while a line is written, a file is opened or
a guard is dropped — and the hook takes it with `try_lock` and keeps its
handle without a lock, so the hook never waits on a lock the panicking
thread can still hold. If the file cannot be opened again after a
main-thread panic, file logging falls back to stderr only, as at startup.

## Testing

`src/logging/tests.rs` (doc 15 §Unit and display-free tests), with no
display and no process-global state except where noted:

- events are captured through the production subscriber over a
  `MakeWriter` on a shared buffer, installed for the test's thread only
  (`capture`): levels, the default filter, `WAYTERM_LOG` values through
  `filter_for`, and the own-targets rule. Other modules' tests use the
  same helper for the events of §What is logged. It keeps a second, silent
  subscriber registered, so a parallel test without one cannot turn a log
  call off for the whole process;
- control characters in a message, a field, an error and a span's field,
  and a multi-line panic record, through the production subscriber to a
  buffer and a file;
- the log path from given `XDG_STATE_HOME` and `HOME` values, never from
  the environment;
- the file sink against a temporary directory: the line written, the
  modes, appending; and the failure paths — a parent that is a file, a
  read-only directory — falling back without a panic;
- `init` twice: this one test installs the process-wide subscriber and
  hook for the test binary, pointed at a buffer and a temporary file;
- `describe_panic` on synthesized payloads, and a main-thread panic
  caught with `catch_unwind` as glib catches one: run alone in a child
  process of the test binary, so the real global subscriber and panic
  hook are installed on the thread that panics without a parallel test
  runner watching a global hook across threads. The file holds each
  panic's line and the lines logged after it, in order, and `flush()`
  afterwards still ends file logging.

## Limitations

- No rotation, size cap or clean-up: the file grows until the user
  removes it, and a server that keeps causing logged failures can make it
  grow without limit. No log shipping, no journald or syslog target.
- An escaped character looks the same as the characters of its escape: a
  file name with a real newline and one with a backslash and an `n` are
  both logged as `\n`, since a backslash is left as it is.
- The previous panic hook's report on stderr is not escaped: a panic
  message that quotes a server's text could add lines there, though not
  in the log file.
- Six `eprintln!` calls remain in `src/`, none of them a diagnostic that
  bypasses the log. Four are in `src/logging.rs` and run before the
  subscriber exists: an invalid `WAYTERM_LOG` value, a logger that cannot
  be installed, no state directory, and a log file that cannot be opened.
  Two are test code: the skip note of a test that needs `ssh-keygen`
  (`transport/connection.rs`) and a GTK critical echoed by a session tree
  widget test (`ui/panels/session_tree.rs`).
- The events are those of §What is logged, which follow what used to be
  stderr notes plus the connection, store, SFTP and theme paths. The RDP
  and VNC engines (`src/rdp`, `src/vnc`) log nothing; of RDP only the
  tab's trust-record and window failures are logged.
- A scheme or color row that cannot be used is warned about each time the
  settings are applied, which is after any setting changes, not once per
  run. Other unusable rows, such as a cursor shape or a line height, keep
  their default without a log line (doc 02 §View options).
- Reconnect events carry the attempt number but not the host: the
  reconnect driver does not know what it redials (doc 03 §Reconnect). The
  supervisor's line for the dial that follows names it.
- No log viewer, and no setting: the filter is the environment variable
  only, read once at startup.
- Dependencies' own `tracing` and `log` output is never recorded
  (§Filter), so a D-Bus or SSH library problem shows only through the
  error Wayterm reports for it.
- Only the shutdown path and a main-thread panic flush the file. A
  process that is killed, or that aborts elsewhere (an uncaught panic on
  another thread's FFI boundary, say), can lose the last events still
  queued for the writer thread. If the file cannot be opened again after
  a main-thread panic, file logging falls back to stderr only.
- Under sustained load the non-blocking writer drops events rather than
  block the thread that logs.
- Stderr is written on the thread that logs, as `eprintln!` was: a stderr
  that stalls — a full pipe nobody reads — stalls that thread, the GTK
  main thread included.
- The file's modes are set when it is created; an existing file or
  directory keeps the modes it has.
