//! Where the tab's shell is, asked of the remote over the shared
//! connection for shells that do not report it with OSC 7 (doc 07
//! §Following the shell). Each probe runs one remote script
//! (`transport::remote_script`).
//!
//! A tmux tab asks tmux for its session's active pane. A plain tab walks
//! up from the probe to this connection's SSH server process and takes its
//! one child on a terminal that is not a tmux tab's: the tab's shell. The
//! answer is the working directory of that terminal's foreground process
//! (the shell itself at a prompt), read from `/proc`, so plain tabs need a
//! Linux remote. Two plain tabs on one connection cannot be told apart and
//! get no answer, and neither does a shell running tmux by hand: tmux's
//! client is not where the pane is.

use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::sync::oneshot;

use crate::transport::connection::SshConnection;
use crate::transport::remote_script::run_script;
use crate::transport::ssh::shell_quote;

/// Prefixes the answer, since login-shell startup files may print too.
const MARKER: &str = "wayterm-cwd:";
/// A slower probe is dropped and the sidebar stays where it is.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// More output than this is not a path.
const MAX_OUTPUT: usize = 64 * 1024;

/// The plain-shell walk. Children come from `/proc/<pid>/task/<pid>/children`,
/// or a `PPid` scan where the kernel lacks it. A tmux tab's terminal runs
/// `SSHTransport`'s `tmux new -A -s wayterm-…`, itself or under the login
/// shell's `-c`. The answer is printed between NULs, which no name holds,
/// and `echo .` keeps a name's own final newlines from being stripped.
const SHELL_SCRIPT: &str = r#"p=$$
while :; do
  c=$(cat /proc/$p/comm 2>/dev/null) || exit 0
  case $c in sshd*|dropbear) break ;; esac
  p=$(sed -n 's/^PPid:[[:space:]]*//p' /proc/$p/status 2>/dev/null)
  [ -n "$p" ] && [ "$p" -gt 1 ] || exit 0
done
kids=$(cat /proc/$p/task/$p/children 2>/dev/null)
[ -n "$kids" ] || kids=$(grep -ls "^PPid:[[:space:]]*$p\$" /proc/[0-9]*/status | cut -d/ -f3)
shell=
for k in $kids; do
  case $(readlink /proc/$k/fd/0 2>/dev/null) in /dev/pts/*|/dev/tty*) ;; *) continue ;; esac
  case $(tr '\0' ' ' 2>/dev/null </proc/$k/cmdline) in
    *" new -A -s wayterm-"*|*" new -A -s 'wayterm-"*) continue ;;
  esac
  stat=$(cat /proc/$k/stat 2>/dev/null) || continue
  set -- ${stat##*)}
  [ -z "$shell" ] || exit 0
  shell=$k fg=$6
done
[ -n "$shell" ] || exit 0
case $(cat /proc/$fg/comm 2>/dev/null) in tmux*) exit 0 ;; esac
dir=$(readlink /proc/$fg/cwd 2>/dev/null && echo .) || dir=$(readlink /proc/$shell/cwd 2>/dev/null && echo .) || exit 0
printf '\0wayterm-cwd:%s\0' "${dir%??}"
"#;

/// Asks the remote where one tab's shell is. Holds the connection weakly,
/// so a probe never keeps a released connection alive.
#[derive(Clone, Debug)]
pub struct ShellCwdProbe {
    connection: Weak<SshConnection>,
    /// The tab's tmux session (`wayterm-<name>`), or `None` for a plain shell.
    tmux_session: Option<String>,
}

impl ShellCwdProbe {
    pub fn new(connection: &Arc<SshConnection>, tmux_session: Option<String>) -> Self {
        Self {
            connection: Arc::downgrade(connection),
            tmux_session,
        }
    }

    /// Run on the current tokio runtime; the reply is the directory, or
    /// `None` when the remote could not say.
    pub fn spawn(&self) -> oneshot::Receiver<Option<String>> {
        let (reply, reply_rx) = oneshot::channel();
        let probe = self.clone();
        tokio::spawn(async move {
            let _ = reply.send(probe.run().await);
        });
        reply_rx
    }

    pub async fn run(&self) -> Option<String> {
        let connection = self.connection.upgrade()?;
        let script = probe_script(self.tmux_session.as_deref());
        let output =
            tokio::time::timeout(PROBE_TIMEOUT, run_script(&connection, &script, MAX_OUTPUT))
                .await
                .ok()??;
        parse_probe_output(&output)
    }
}

/// The script `sh` reads: tmux's view of the session's active pane, or the
/// plain-shell walk.
pub fn probe_script(tmux_session: Option<&str>) -> String {
    match tmux_session {
        // `=` matches the name exactly; the trailing `:` picks the
        // session's current window, and with it the active pane. `-u`
        // has tmux print the path as it is in any locale.
        Some(name) => format!(
            "dir=$(tmux -u display-message -p -t {} '#{{pane_current_path}}' 2>/dev/null && echo .) || exit 0\n\
             printf '\\0{MARKER}%s\\0' \"${{dir%??}}\"\n",
            shell_quote(&format!("={}:", tmux_target_name(name)))
        ),
        None => SHELL_SCRIPT.to_string(),
    }
}

/// tmux turns `:` and `.` in a session name into `_`, `new -A -s` included,
/// so the exact-match target has to as well.
fn tmux_target_name(name: &str) -> String {
    name.replace([':', '.'], "_")
}

/// The directory in the probe's output: the last answer a NUL ends, if it
/// is marked and an absolute path.
pub fn parse_probe_output(output: &[u8]) -> Option<String> {
    let end = output.iter().rposition(|&byte| byte == 0)?;
    let answer = output[..end].rsplit(|&byte| byte == 0).next()?;
    let path = String::from_utf8_lossy(answer.strip_prefix(MARKER.as_bytes())?);
    path.starts_with('/').then(|| path.into_owned())
}

#[cfg(test)]
mod tests;
