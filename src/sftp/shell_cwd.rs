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
//!
//! The same connection is asked where a login starts ([`StartDir`]), which
//! is normally what the server's relative paths start from.

use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::sync::oneshot;

use crate::transport::connection::SshConnection;
use crate::transport::remote_script::run_script;
use crate::transport::ssh::shell_quote;

/// Prefixes the answer, since login-shell startup files may print too.
const MARKER: &str = "wayterm-cwd:";

/// Precedes the answer of [`START_SCRIPT`].
const START_MARKER: &str = "wayterm-start:";
/// A slower probe is dropped and the sidebar stays where it is.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// More output than this is not a path.
const MAX_OUTPUT: usize = 64 * 1024;

/// The plain-shell walk. Children come from `/proc/<pid>/task/<pid>/children`,
/// or a `PPid` scan where the kernel lacks it. A tmux tab's terminal runs
/// `SSHTransport`'s `tmux new -A -s wayterm-…`, itself or under the login
/// shell's `-c`. The answer is printed between NULs, which no name holds,
/// and `echo .` keeps a name's own final newlines from being stripped. The
/// link of a removed directory reads as its old name with ` (deleted)`
/// added: a name ending so is answered only if it is that directory.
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
cwd_of() {
  dir=$(readlink /proc/$1/cwd 2>/dev/null && echo .) || return
  dir=${dir%??}
  case $dir in *' (deleted)') [ "$dir" -ef /proc/$1/cwd ] ;; esac
}
cwd_of $fg || cwd_of $shell || exit 0
printf '\0wayterm-cwd:%s\0' "$dir"
"#;

/// Prints the directory an exec channel starts in: the login's home,
/// where sshd starts its SFTP server too unless the server's settings say
/// otherwise. And `$HOME`, where that names the directory through a link.
const START_SCRIPT: &str = r#"dir=$(pwd -P && echo .) || exit 0
link=
[ "$(cd -P -- "$HOME" 2>/dev/null && pwd -P && echo .)" = "$dir" ] && link=$HOME
printf '\0wayterm-start:%s\0%s\0' "${dir%??}" "$link"
"#;

/// Where a login over the connection starts (doc 07 §Opening files).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartDir {
    /// The physical directory.
    pub path: String,
    /// `$HOME`, where it is another name for [`StartDir::path`].
    pub link: Option<String>,
}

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
        let script = probe_script(self.tmux_session.as_deref());
        parse_probe_output(&self.output_of(&script).await?)
    }

    /// Ask where a login starts, as [`ShellCwdProbe::spawn`] asks where
    /// the shell is.
    pub fn spawn_start(&self) -> oneshot::Receiver<Option<StartDir>> {
        let (reply, reply_rx) = oneshot::channel();
        let probe = self.clone();
        tokio::spawn(async move {
            let output = probe.output_of(START_SCRIPT).await;
            let _ = reply.send(output.and_then(|output| parse_start_output(&output)));
        });
        reply_rx
    }

    async fn output_of(&self, script: &str) -> Option<Vec<u8>> {
        let connection = self.connection.upgrade()?;
        tokio::time::timeout(PROBE_TIMEOUT, run_script(&connection, script, MAX_OUTPUT))
            .await
            .ok()?
    }
}

/// [`START_SCRIPT`]'s answer: the last two strings a NUL ends, the first
/// of them marked and an absolute path.
pub fn parse_start_output(output: &[u8]) -> Option<StartDir> {
    let mut parts = output.strip_suffix(b"\0")?.rsplit(|&byte| byte == 0);
    let link = String::from_utf8_lossy(parts.next()?);
    let marked = parts.next()?.strip_prefix(START_MARKER.as_bytes())?;
    let path = String::from_utf8_lossy(marked);
    if !path.starts_with('/') {
        return None;
    }
    let link = link.trim_end_matches('/');
    let link = (link.starts_with('/') && link != path).then(|| link.to_string());
    Some(StartDir {
        path: path.into_owned(),
        link,
    })
}

/// The script `sh` reads: tmux's view of the session's active pane, or the
/// plain-shell walk.
pub fn probe_script(tmux_session: Option<&str>) -> String {
    match tmux_session {
        // `=` matches the name exactly; the trailing `:` picks the
        // session's current window, and with it the active pane. `-u`
        // has tmux print the path as it is in any locale. tmux reads it
        // from the same link as the plain walk, so a removed directory
        // ends in ` (deleted)` here too and names nothing.
        Some(name) => format!(
            "dir=$(tmux -u display-message -p -t {} '#{{pane_current_path}}' 2>/dev/null && echo .) || exit 0\n\
             dir=${{dir%??}}\n\
             case $dir in *' (deleted)') [ -d \"$dir\" ] || exit 0 ;; esac\n\
             printf '\\0{MARKER}%s\\0' \"$dir\"\n",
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
