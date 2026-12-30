//! [`LocalTransport`]: the user's shell on a `forkpty` pseudo-terminal
//! (doc 06 §Local shell).

use std::ffi::{CString, OsStr, OsString};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::store::model::SessionConfig;
use crate::transport::types::{
    SharedState, Transport, TransportError, TransportEvent, TransportState, TransportType,
};

/// Fallback when neither the session nor `$SHELL` names a shell.
const DEFAULT_SHELL: &str = "/bin/sh";
/// How long a hung-up child gets to exit before it is sent `SIGKILL`.
const REAP_KILL_AFTER: Duration = Duration::from_secs(5);
/// Highest descriptor the pre-5.9-kernel fallback closes in the child
/// (`close_range(2)` needs no bound).
const FALLBACK_CLOSE_LIMIT: libc::c_int = 65_536;
const REAP_POLL: Duration = Duration::from_millis(20);
/// How often the reader asks whether the shell has exited.
const EXIT_POLL: Duration = Duration::from_millis(100);
/// The most the reader still forwards once the shell has exited. A PTY queues
/// far less, so all the shell wrote fits, while a job it left behind may
/// write for ever.
const EXIT_DRAIN_LIMIT: usize = 64 * 1024;
/// Where the child keeps its status pipe, just above stderr.
const STATUS_FD: libc::c_int = 3;
/// The step a child reports on its status pipe, ahead of the errno.
const CHDIR_FAILED: u8 = 1;
const EXEC_FAILED: u8 = 2;

/// The user's shell on a local PTY. The reader task pushes output from the
/// master side and watches the child: a shell that has exited is reaped and
/// reported as `SessionEnded`, whatever still holds the PTY.
pub struct LocalTransport {
    /// The shell as configured; resolved against `$PATH` at connect.
    shell: PathBuf,
    working_dir: Option<PathBuf>,
    master: Option<Arc<AsyncFd<OwnedFd>>>,
    /// The child's pid until someone takes it to reap it (0 = none), so it
    /// is waited for exactly once — a reaped pid may be reused.
    child_pid: Arc<AtomicI32>,
    reader_task: Option<JoinHandle<()>>,
    event_tx: mpsc::Sender<TransportEvent>,
    cancel_token: CancellationToken,
    /// The terminal's measured grid at connect time.
    initial_rows: u32,
    initial_cols: u32,
    /// Shared with the reader task, which ends the connection when the shell
    /// exits.
    state: SharedState,
}

impl LocalTransport {
    pub fn new(
        config: &SessionConfig,
        event_tx: mpsc::Sender<TransportEvent>,
        initial_rows: u32,
        initial_cols: u32,
    ) -> Self {
        let shell = select_shell(config.local_shell.as_deref(), std::env::var_os("SHELL"));
        let working_dir = config
            .local_working_dir
            .as_deref()
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
        Self {
            shell,
            working_dir,
            master: None,
            child_pid: Arc::new(AtomicI32::new(0)),
            reader_task: None,
            cancel_token: CancellationToken::new(),
            initial_rows,
            initial_cols,
            state: SharedState::new(event_tx.clone()),
            event_tx,
        }
    }

    fn master(&self) -> Result<Arc<AsyncFd<OwnedFd>>, TransportError> {
        self.master.clone().ok_or(TransportError::Disconnected)
    }
}

/// The session's shell, else `$SHELL`, else `/bin/sh`; empty means unset.
fn select_shell(local_shell: Option<&str>, env_shell: Option<OsString>) -> PathBuf {
    if let Some(shell) = local_shell.filter(|s| !s.is_empty()) {
        return PathBuf::from(shell);
    }
    match env_shell.filter(|s| !s.is_empty()) {
        Some(shell) => PathBuf::from(shell),
        None => PathBuf::from(DEFAULT_SHELL),
    }
}

/// A bare name (`zsh`) is looked up in `$PATH`; anything with a slash is
/// taken as is. Done before the fork: the child may only call
/// async-signal-safe functions, so it gets `execve` and a full path.
fn resolve_shell(shell: &Path) -> Result<PathBuf, TransportError> {
    let not_found =
        || TransportError::ConnectionFailed(format!("shell not found: {}", shell.display()));
    if shell.as_os_str().as_bytes().contains(&b'/') {
        return is_executable(shell)
            .then(|| shell.to_path_buf())
            .ok_or_else(not_found);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(shell))
        .find(|candidate| is_executable(candidate))
        .ok_or_else(not_found)
}

fn is_executable(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid NUL-terminated string.
    path.is_file() && unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } == 0
}

/// The child's environment: ours, with the terminal's identity on top.
fn child_env() -> Vec<CString> {
    let mut env: Vec<CString> = std::env::vars_os()
        .filter(|(key, _)| key != "TERM" && key != "COLORTERM")
        .filter_map(|(key, value)| {
            let mut entry = key.as_bytes().to_vec();
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            CString::new(entry).ok()
        })
        .collect();
    env.push(c"TERM=xterm-256color".to_owned());
    env.push(c"COLORTERM=truecolor".to_owned());
    env
}

fn to_cstring(s: &OsStr) -> Result<CString, TransportError> {
    CString::new(s.as_bytes())
        .map_err(|_| TransportError::ConnectionFailed(format!("NUL in {}", s.to_string_lossy())))
}

fn winsize(rows: u32, cols: u32) -> libc::winsize {
    libc::winsize {
        ws_row: u16::try_from(rows).unwrap_or(u16::MAX),
        ws_col: u16::try_from(cols).unwrap_or(u16::MAX),
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// Fork `shell` on a new PTY sized `size`, in `cwd` when given. Returns the
/// master fd (non-blocking, close-on-exec) and the child's pid.
fn spawn_shell(
    shell: &Path,
    cwd: Option<&Path>,
    size: libc::winsize,
) -> Result<(OwnedFd, libc::pid_t), TransportError> {
    // Everything the child needs is allocated here: after the fork it may
    // only make async-signal-safe calls.
    let shell_c = to_cstring(shell.as_os_str())?;
    let argv = [shell_c.as_ptr(), std::ptr::null()];
    let env = child_env();
    let envp: Vec<*const libc::c_char> = env
        .iter()
        .map(|entry| entry.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();
    let cwd_c = cwd.map(|dir| to_cstring(dir.as_os_str())).transpose()?;
    // SAFETY: sysconf has no preconditions.
    let open_max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let close_limit = libc::c_int::try_from(open_max)
        .unwrap_or(FALLBACK_CLOSE_LIMIT)
        .clamp(3, FALLBACK_CLOSE_LIMIT);
    // The child says here why it could not start the shell; exec closes it.
    let (mut status_rx, status_tx) = io::pipe()?;

    let mut master: libc::c_int = -1;
    // SAFETY: the out-pointer is valid; null name/termios are allowed.
    let pid = unsafe { libc::forkpty(&mut master, std::ptr::null_mut(), std::ptr::null(), &size) };
    if pid < 0 {
        return Err(io::Error::last_os_error().into());
    }
    if pid == 0 {
        // SAFETY: child side — async-signal-safe calls only, then exec or
        // `_exit`. Signal state is inherited across exec, so put back what
        // the runtime changed (Rust ignores SIGPIPE).
        unsafe {
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
            for signal in 1..32 {
                libc::signal(signal, libc::SIG_DFL);
            }
            // The terminal sends UTF-8: in canonical mode, Backspace must
            // erase a whole character, not its last byte.
            let mut modes: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut modes) == 0 {
                modes.c_iflag |= libc::IUTF8;
                libc::tcsetattr(0, libc::TCSANOW, &modes);
            }
            // The status pipe moves below the descriptors about to close.
            if status_tx.as_raw_fd() != STATUS_FD {
                libc::dup2(status_tx.as_raw_fd(), STATUS_FD);
            }
            libc::fcntl(STATUS_FD, libc::F_SETFD, libc::FD_CLOEXEC);
            close_inherited_fds(STATUS_FD + 1, close_limit);
            if let Some(dir) = &cwd_c
                && libc::chdir(dir.as_ptr()) != 0
            {
                give_up(CHDIR_FAILED, 126);
            }
            libc::execve(shell_c.as_ptr(), argv.as_ptr(), envp.as_ptr());
            give_up(EXEC_FAILED, 127);
        }
    }

    // SAFETY: forkpty returned a fresh master fd that nothing else owns.
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    drop(status_tx);
    // Returns once the child has exec'd, which closes the pipe, or has said
    // why it could not.
    let mut report = Vec::new();
    let _ = status_rx.read_to_end(&mut report);
    if let Some(error) = start_failure(&report, shell, cwd) {
        drop(master);
        tokio::spawn(reap(pid));
        return Err(error);
    }
    let raw = master.as_raw_fd();
    // SAFETY: plain fcntl flag updates on a valid fd.
    let flagged = unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFL);
        flags >= 0
            && libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
            && libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) == 0
    };
    if !flagged {
        let err = io::Error::last_os_error();
        drop(master);
        tokio::spawn(reap(pid));
        return Err(err.into());
    }
    Ok((master, pid))
}

/// In the forked child: report `step` and errno on the status pipe, then
/// exit with `code`.
///
/// # Safety
///
/// Child side of a fork only: raw syscalls, async-signal-safe.
unsafe fn give_up(step: u8, code: libc::c_int) -> ! {
    let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    let [a, b, c, d] = errno.to_ne_bytes();
    let report = [step, a, b, c, d];
    // SAFETY: writing a buffer on our stack, of its length, then leaving.
    unsafe {
        libc::write(STATUS_FD, report.as_ptr().cast(), report.len());
        libc::_exit(code)
    }
}

/// The error a child's `report` stands for; `None` once it has exec'd.
fn start_failure(report: &[u8], shell: &Path, cwd: Option<&Path>) -> Option<TransportError> {
    let (&step, errno) = report.split_first()?;
    let error = io::Error::from_raw_os_error(i32::from_ne_bytes(errno.try_into().ok()?));
    let what = match cwd {
        Some(dir) if step == CHDIR_FAILED => {
            format!("cannot enter working directory {}", dir.display())
        }
        _ => format!("cannot run shell {}", shell.display()),
    };
    Some(TransportError::ConnectionFailed(format!("{what}: {error}")))
}

/// In the forked child: close every descriptor from `first` up, so the shell
/// inherits only its terminal. Without this it also inherited whatever the
/// process held without close-on-exec at fork time — notably another
/// tab's PTY master in the window between `forkpty` and its `FD_CLOEXEC`,
/// which would let that tab's shell read and type into this one, and keep
/// its slave from ever reporting `EIO`. Terminal emulators conventionally
/// do this (VTE does).
///
/// # Safety
///
/// Child side of a fork only: raw syscalls, async-signal-safe.
unsafe fn close_inherited_fds(first: libc::c_int, fallback_limit: libc::c_int) {
    // SAFETY: close_range(first, ~0U, 0) takes plain integers.
    let closed = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            libc::c_long::from(first),
            libc::c_long::from(u32::MAX),
            libc::c_long::from(0_u32),
        )
    };
    if closed == 0 {
        return;
    }
    // Kernels before 5.9 have no close_range: close one by one.
    for fd in first..fallback_limit {
        // SAFETY: closing a descriptor we may not hold is a harmless EBADF.
        unsafe { libc::close(fd) };
    }
}

/// Take the pid so it is reaped once, by whoever gets there first.
fn take_pid(pid: &AtomicI32) -> Option<libc::pid_t> {
    Some(pid.swap(0, Ordering::SeqCst)).filter(|&pid| pid > 0)
}

/// Wait for `pid` without blocking a thread. A child that ignores the
/// hangup gets `SIGKILL` after [`REAP_KILL_AFTER`], so no zombie remains.
async fn reap(pid: libc::pid_t) {
    let kill_at = Instant::now() + REAP_KILL_AFTER;
    let mut killed = false;
    loop {
        let mut status = 0;
        // SAFETY: waitpid on our own child with a valid status pointer.
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if r == pid {
            return;
        }
        if r < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return; // ECHILD: already reaped.
        }
        if !killed && Instant::now() >= kill_at {
            // SAFETY: signalling our own, not yet reaped, child.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            killed = true;
        }
        tokio::time::sleep(REAP_POLL).await;
    }
}

/// Whether the child `pid` has exited. It is left for [`reap`] to collect.
fn has_exited(pid: libc::pid_t) -> bool {
    // SAFETY: an all-zero siginfo_t is valid, and waitid only writes to it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    // SAFETY: waitid on our own child with a valid siginfo pointer.
    if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) } != 0 {
        // ECHILD: already collected, so gone.
        return io::Error::last_os_error().kind() != io::ErrorKind::Interrupted;
    }
    // SAFETY: waitid filled in the child's fields, or left them zero.
    unsafe { info.si_pid() == pid }
}

/// Return once the shell `pid` has exited. The PTY cannot tell: a job the
/// shell left behind keeps the slave open.
async fn wait_for_exit(pid: libc::pid_t) {
    while !has_exited(pid) {
        tokio::time::sleep(EXIT_POLL).await;
    }
}

/// Read what the non-blocking `master` holds.
fn read_master(master: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: reading into a buffer we borrow, of the length we pass.
    let n = unsafe { libc::read(master, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// Forward what an exited shell left queued on `master`, at most
/// [`EXIT_DRAIN_LIMIT`]. `false` when the tab is closed.
async fn forward_rest(
    master: RawFd,
    buf: &mut [u8],
    event_tx: &mpsc::Sender<TransportEvent>,
) -> bool {
    let mut left = EXIT_DRAIN_LIMIT;
    while left > 0 {
        match read_master(master, buf) {
            Ok(n @ 1..) => {
                let event = TransportEvent::DataReceived(buf[..n].to_vec());
                if event_tx.send(event).await.is_err() {
                    return false;
                }
                left = left.saturating_sub(n);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // Nothing left to read.
            _ => break,
        }
    }
    true
}

/// The only read path: push every chunk from the master as `DataReceived`
/// until the shell `pid` exits or the child's side closes (`EIO`), then reap
/// the child and report: `SessionEnded` when the shell exited,
/// `ConnectionLost` after a read error. The state is `Disconnected` by the
/// time either arrives.
async fn read_loop(
    master: Arc<AsyncFd<OwnedFd>>,
    pid: libc::pid_t,
    child_pid: Arc<AtomicI32>,
    state: SharedState,
    event_tx: mpsc::Sender<TransportEvent>,
    cancel: CancellationToken,
) {
    let mut buf = vec![0u8; 8192];
    let shell_exit = wait_for_exit(pid);
    tokio::pin!(shell_exit);
    let exited = loop {
        let guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            // Before the reads, so steady output cannot starve it.
            () = &mut shell_exit => {
                if !forward_rest(master.as_raw_fd(), &mut buf, &event_tx).await {
                    return; // tab closed
                }
                break true;
            }
            guard = master.readable() => guard,
        };
        let mut guard = match guard {
            Ok(guard) => guard,
            Err(e) => {
                let _ = event_tx.try_send(TransportEvent::Error(e.to_string()));
                break false;
            }
        };
        let read = guard.try_io(|fd| read_master(fd.as_raw_fd(), &mut buf));
        match read {
            Err(_would_block) => continue,
            Ok(Ok(0)) => break true,
            Ok(Ok(n)) => {
                let event = TransportEvent::DataReceived(buf[..n].to_vec());
                if event_tx.send(event).await.is_err() {
                    return; // tab closed
                }
            }
            Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
            // EIO: every slave fd is closed.
            Ok(Err(e)) if e.raw_os_error() == Some(libc::EIO) => break true,
            Ok(Err(e)) => {
                let _ = event_tx.try_send(TransportEvent::Error(e.to_string()));
                break false;
            }
        }
    };
    // Reap in a task of its own: `disconnect` aborting this reader must
    // not leave a zombie behind.
    if let Some(pid) = take_pid(&child_pid) {
        let _ = tokio::spawn(reap(pid)).await;
    }
    state.set(TransportState::Disconnected);
    let event = if exited {
        TransportEvent::SessionEnded
    } else {
        TransportEvent::ConnectionLost
    };
    let _ = event_tx.send(event).await;
}

#[async_trait]
impl Transport for LocalTransport {
    async fn connect(&mut self) -> Result<(), TransportError> {
        if self.state.get() == TransportState::Connected {
            return Err(TransportError::ChannelError("already connected".into()));
        }
        // A shell that exited left its PTY and reader behind.
        self.disconnect().await?;
        self.state.set(TransportState::Connecting);

        let spawned = resolve_shell(&self.shell).and_then(|shell| {
            if let Some(dir) = self.working_dir.as_deref().filter(|dir| !dir.is_dir()) {
                return Err(TransportError::ConnectionFailed(format!(
                    "working directory not found: {}",
                    dir.display()
                )));
            }
            let size = winsize(self.initial_rows, self.initial_cols);
            spawn_shell(&shell, self.working_dir.as_deref(), size)
        });
        let (master, pid) = match spawned {
            Ok(spawned) => spawned,
            Err(e) => {
                self.state.set(TransportState::Disconnected);
                return Err(e);
            }
        };
        self.child_pid.store(pid, Ordering::SeqCst);
        // SAFETY: the OwnedFd owns the open master fd and always reports
        // that same fd, so it stays valid for the AsyncFd's whole life.
        let master = match unsafe { AsyncFd::register(master) } {
            Ok(master) => Arc::new(master),
            Err(e) => {
                if let Some(pid) = take_pid(&self.child_pid) {
                    tokio::spawn(reap(pid));
                }
                self.state.set(TransportState::Disconnected);
                return Err(std::io::Error::from(e).into());
            }
        };

        self.cancel_token = CancellationToken::new();
        // Connected before the reader starts, so an end it reports at once
        // is never overwritten.
        self.state.set(TransportState::Connected);
        self.reader_task = Some(tokio::spawn(read_loop(
            master.clone(),
            pid,
            self.child_pid.clone(),
            self.state.clone(),
            self.event_tx.clone(),
            self.cancel_token.clone(),
        )));
        self.master = Some(master);
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), TransportError> {
        self.cancel_token.cancel();
        if let Some(task) = self.reader_task.take() {
            task.abort();
            // Wait so the reader's handle on the master is gone too.
            let _ = task.await;
        }
        // Closing the master hangs up the PTY: the shell gets SIGHUP.
        self.master = None;
        if let Some(pid) = take_pid(&self.child_pid) {
            tokio::spawn(reap(pid));
        }
        self.state.set(TransportState::Disconnected);
        Ok(())
    }

    fn state(&self) -> TransportState {
        self.state.get()
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), TransportError> {
        let master = self.master()?;
        let mut rest = data;
        while !rest.is_empty() {
            let mut guard = master.writable().await?;
            let written = guard.try_io(|fd| {
                // SAFETY: writing from a slice we borrow, of its length.
                let n = unsafe { libc::write(fd.as_raw_fd(), rest.as_ptr().cast(), rest.len()) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match written {
                Err(_would_block) => continue,
                Ok(Ok(n)) => rest = &rest[n..],
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(e)) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// `TIOCSWINSZ` on the master; the kernel sends `SIGWINCH` to the
    /// child's foreground process group.
    async fn resize(&mut self, rows: u32, cols: u32) -> Result<(), TransportError> {
        let master = self.master()?;
        let size = winsize(rows, cols);
        // SAFETY: TIOCSWINSZ reads one `winsize` from a valid pointer.
        if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    /// Ignored: tmux persistence keeps a remote shell alive across dropped
    /// connections, and a local shell has no connection to drop.
    fn set_tmux_enabled(&mut self, _enabled: bool, _session_name: String) {}

    fn transport_type(&self) -> TransportType {
        TransportType::LocalPTY
    }

    fn description(&self) -> String {
        self.shell.display().to_string()
    }
}

/// A transport dropped without `disconnect` (the tab's close timed out)
/// still hangs up its shell and reaps it.
impl Drop for LocalTransport {
    fn drop(&mut self) {
        self.cancel_token.cancel();
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
        if let (Some(pid), Ok(runtime)) = (
            take_pid(&self.child_pid),
            tokio::runtime::Handle::try_current(),
        ) {
            runtime.spawn(reap(pid));
        }
    }
}

#[cfg(test)]
mod tests;
