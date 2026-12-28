//! Keys that can sign in without asking the user: an SSH agent's and the
//! default key files (doc 04 §Keys and agents).

use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::AgentClient;
use russh::keys::{Error, PublicKey};
use tokio::net::UnixStream;
use tokio::time::timeout;

/// Where agents listen when `SSH_AUTH_SOCK` does not say, under
/// `$XDG_RUNTIME_DIR`: OpenSSH's user unit (two spellings), GCR, GNOME
/// Keyring, GnuPG.
const RUNTIME_SOCKETS: [&str; 5] = [
    "ssh-agent.socket",
    "ssh-agent",
    "gcr/ssh",
    "keyring/ssh",
    "gnupg/S.gpg-agent.ssh",
];

/// The types that few servers take yet come last: only so many are offered.
const KEY_FILES: [&str; 5] = [
    "id_ed25519",
    "id_ecdsa",
    "id_rsa",
    "id_mldsa44_ed25519",
    "id_mldsa87_p384",
];

/// How long an agent may take to list its keys; signing may wait on the
/// user and has no limit.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// The agent sockets and key files a session may use, in order. The
/// default is none.
#[derive(Clone, Debug, Default)]
pub struct Identities {
    agent_sockets: Vec<PathBuf>,
    key_files: Vec<PathBuf>,
}

/// An agent that answered with at least one key.
pub(super) struct Agent {
    pub client: AgentClient<UnixStream>,
    pub keys: Vec<PublicKey>,
}

impl Identities {
    /// The current user's: `SSH_AUTH_SOCK`, `$XDG_RUNTIME_DIR` and `~/.ssh`.
    pub fn from_env() -> Self {
        let dir = |name| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self::at(
            dir("SSH_AUTH_SOCK").as_deref(),
            dir("XDG_RUNTIME_DIR").as_deref(),
            dir("HOME").map(|home| home.join(".ssh")).as_deref(),
        )
    }

    pub fn at(
        auth_sock: Option<&Path>,
        runtime_dir: Option<&Path>,
        ssh_dir: Option<&Path>,
    ) -> Self {
        let well_known = runtime_dir
            .into_iter()
            .flat_map(|dir| RUNTIME_SOCKETS.map(|name| dir.join(name)))
            .filter(|path| Some(path.as_path()) != auth_sock);
        Self {
            agent_sockets: auth_sock
                .map(Path::to_path_buf)
                .into_iter()
                .chain(well_known)
                .collect(),
            key_files: ssh_dir
                .into_iter()
                .flat_map(|dir| KEY_FILES.map(|name| dir.join(name)))
                .collect(),
        }
    }

    pub(super) fn key_files(&self) -> &[PathBuf] {
        &self.key_files
    }

    /// The first agent that holds a key, or why there is none.
    pub(super) async fn open_agent(&self) -> Result<Agent, &'static str> {
        // SAFETY: `geteuid` only reads the process's credentials.
        let user = unsafe { libc::geteuid() };
        let mut empty = false;
        for path in self.agent_sockets.iter().filter(|p| is_socket_of(p, user)) {
            match timeout(LIST_TIMEOUT, list_keys(path)).await {
                Ok(Ok(agent)) if !agent.keys.is_empty() => return Ok(agent),
                Ok(Ok(_)) => empty = true,
                Ok(Err(err)) => {
                    tracing::debug!(socket = %path.display(), error = %err, "SSH agent unusable");
                }
                Err(_) => {
                    tracing::debug!(socket = %path.display(), "SSH agent did not answer");
                }
            }
        }
        Err(if empty {
            "the SSH agent holds no keys (add one with ssh-add)"
        } else {
            "no SSH agent found (SSH_AUTH_SOCK is unset or unusable, and no other agent answered)"
        })
    }
}

/// Whether `path` is, or links to, a socket that `user` owns.
fn is_socket_of(path: &Path, user: u32) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket() && meta.uid() == user)
}

/// Connect and list; certificate identities are not supported.
async fn list_keys(path: &Path) -> Result<Agent, Error> {
    let mut client = AgentClient::connect_uds(path).await?;
    let keys = client
        .request_identities()
        .await?
        .into_iter()
        .filter_map(|identity| match identity {
            AgentIdentity::PublicKey { key, .. } => Some(key),
            AgentIdentity::Certificate { .. } => None,
        })
        .collect();
    Ok(Agent { client, keys })
}

#[cfg(test)]
pub(super) mod tests;
