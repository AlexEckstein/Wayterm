# Local Shell and Serial

Two byte-stream transports with nothing to dial or authenticate: no
supervisor, host key or credential machinery. Both open as terminal tabs
through the transport factory (doc 03 §Transport factory); the connect
flow (`src/ui/tabs/local.rs`) starts the terminal directly. A local-shell
tab's sidebar browses this machine's files (doc 07 §Local tabs); a serial
tab has none. The status bar shows the transport's description instead
of a host.

## Local shell

`LocalTransport` (`src/transport/local.rs`) runs the user's shell on a
`forkpty` pseudo-terminal.

- **Shell:** the session's `local_shell`, else `$SHELL`, else `/bin/sh`.
  A bare name (`zsh`) is looked up in `$PATH` before the fork, so the
  child only calls `execve`. A shell that is set but missing, not
  executable or refused by the kernel (a script whose `#!` interpreter is
  missing) is a connect error, never a silent fallback.
- **Working directory:** `local_working_dir` when set; a directory that is
  missing or cannot be entered is a connect error. Unset, the child
  inherits Wayterm's.
- **Environment:** Wayterm's own, with `TERM=xterm-256color` and
  `COLORTERM=truecolor` on top. A `BW_SESSION` Wayterm was started with is
  part of it: the shell is the user's own, as in any terminal. The child
  closes every inherited descriptor above stderr (`close_range`, or one by
  one on kernels before 5.9), but for a pipe on which it reports a failed
  `chdir` or `execve`, and which `execve` closes. `connect` reads that pipe
  before it succeeds.
- **I/O:** an `AsyncFd` reader on the master pushes `DataReceived`, the
  same push model as SSH. `resize` sets `TIOCSWINSZ`; the kernel delivers
  `SIGWINCH` to the child's foreground process group. The PTY opens at the
  terminal's measured grid, with `IUTF8` set, so that Backspace in
  canonical mode erases a whole UTF-8 character.
- **Ending:** the reader watches the shell's process as well as the PTY. A
  shell that exits ends the session even while a job it left behind still
  holds the PTY: what is queued on the master is forwarded first (at most
  64 KiB, so a job that keeps writing cannot delay the end), then the shell
  is reaped and reported as `SessionEnded` (doc 03 §Session end). `EIO` on
  the master (every slave descriptor closed) ends it the same way. An ended
  transport can `connect` again, which starts a new shell.
  `disconnect` closes the master, which hangs up the PTY (`SIGHUP`); the
  transport reaps the child on disconnect and on drop, sending `SIGKILL`
  after 5 s if a hung-up shell lingers, so no zombie remains.
- **tmux** does not apply locally: the flag is accepted and ignored.
- **Host figures:** while the tab is shown, it runs the script an SSH
  tab runs on its server under this machine's `sh`
  (`host_stats::stream_local`), so the status bar's uptime, CPU, memory,
  disks and bandwidth are read from this machine's `/proc` and `df`
  exactly as for a server (doc 04 §Server figures): the `df` jobs run in
  the background, so a hung network mount never stalls the other figures,
  and the window never waits on the script. The uptime is read when the
  tab is shown, and a hidden segment's figure is not read (doc 03
  §Status bar). A serial tab shows none. This `sh` and its `df` get
  Wayterm's environment without `BW_SESSION` (doc 05).

The New Tab picker's "Local shell" and the tab bar's "+" open an unsaved
local session: the login shell in the home directory (doc 03 §New Tab).

## Serial

`SerialTransport` (`src/transport/serial.rs`) opens a serial device with
the `serialport` crate (4.x, by device path; its default `libudev` feature
is off).

- **Settings:** `serial_device`, `serial_baud_rate` (the session dialog
  starts at 115200), `serial_data_bits` (5–8, default 8), `serial_parity`
  (`none`, `odd`, `even`, `mark`, `space`; default `none`),
  `serial_stop_bits` (1–2, default 1) and `serial_flow_control` (`none`,
  `hardware`, `software`; default `none`). They are mapped once; an
  unknown value fails `connect` rather than opening the port with the
  wrong frame.
- **Reads** block, so the reader runs on tokio's blocking pool, waking
  every 100 ms to check its cancel token (a serial line never sends EOF).
  A read error — device unplugged, permission revoked — is
  `ConnectionLost`, so the reconnect policy applies (doc 03 §Reconnect).
  The lost connection's port stays held, so `connect` on the same transport
  lets go of it first, as `disconnect` does.
- **Writes** held off by flow control are retried, and fail once the port
  has taken no byte for 5 s. The limit is on that stall, not on the whole
  write: a paste down a slow line takes as long as it takes. (The port is
  made non-blocking for this: `serialport` opens it blocking, where a
  write waits in the kernel past any limit.)
- **Closing:** `disconnect`, or dropping the transport (a tab whose close
  timed out), stops the reader, also one waiting for room to hand output
  over, and a write still under way, so neither keeps the port open and
  locked for more than 100 ms.
- **`resize`** is a no-op: a serial line has no window size.
- **Description:** `device@baud`, shown in the status bar.

## Limitations

- `mark` and `space` parity are stored but not representable by
  `serialport`; connecting with either fails with "not supported by this
  build" rather than opening with other framing. Linux `CMSPAR` support
  would lift this.
- Reconnecting to a device that vanished and came back is untested; the
  hardware test (`SERIAL_TEST_PEER`, two cabled USB-serial ports) has not
  run against real hardware (doc 15 §Serial).
