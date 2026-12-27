//! The server side of the key setup (doc 04 §Key setup): [`install`] puts a
//! public key into the account's `authorized_keys`, and [`verify`] proves
//! that the key signs in.

use std::path::Path;
use std::time::Duration;

use russh::keys::PublicKey;
use thiserror::Error;
use zeroize::Zeroizing;

use crate::store::model::{SessionConfig, expand_tilde};
use crate::transport::auth::KEY_REJECTED;
use crate::transport::connection::{AuthMethod, SshConnection};
use crate::transport::credentials::CredentialManager;
use crate::transport::hostkey::HostKeyVerifier;
use crate::transport::jump::{dial_jump_host, dial_target, hop_params};
use crate::transport::keys::{KeyError, unlock};
use crate::transport::remote_script::run_script;
use crate::transport::supervisor::{ConnectionSupervisor, HopAuth, Keepalive, dial_direct};
use crate::transport::types::TransportError;

pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(30);

const SCRIPT: &str = include_str!("key_install/install.sh");
const MARKER: &str = "wayterm-key:";
/// Login-shell startup files may print this much before the result.
const MAX_OUTPUT: usize = 256 * 1024;
const MAX_COMMENT: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Installed {
    Added,
    AlreadyThere,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum InstallError {
    /// Nothing reported a result: no shell, or not one that runs the script.
    #[error("the server did not run the install script")]
    NoShell,
    #[error("{0}")]
    Failed(String),
    /// The script may have run: no answer came back.
    #[error("{0}")]
    Unconfirmed(String),
}

impl InstallError {
    fn failed(reason: impl Into<String>) -> Self {
        Self::Failed(reason.into())
    }
}

/// Add `key` to the `authorized_keys` of the account `conn` is signed in to.
pub async fn install(conn: &SshConnection, key: &PublicKey) -> Result<Installed, InstallError> {
    install_within(conn, key, INSTALL_TIMEOUT).await
}

/// As [`install`], with the time limit given.
pub async fn install_within(
    conn: &SshConnection,
    key: &PublicKey,
    limit: Duration,
) -> Result<Installed, InstallError> {
    let script = install_script(key)?;
    let result = match tokio::time::timeout(limit, run_script(conn, &script, MAX_OUTPUT)).await {
        Err(_) => Err(InstallError::Unconfirmed(format!(
            "the server did not answer within {} s",
            limit.as_secs()
        ))),
        Ok(output) => match output.as_deref().and_then(parse_result) {
            Some(result) => result,
            None if conn.is_closed() => {
                Err(InstallError::Unconfirmed("the connection was lost".into()))
            }
            None => Err(InstallError::NoShell),
        },
    };
    let (host, port) = (conn.host(), conn.port());
    match &result {
        Ok(installed) => tracing::info!(host = %host, port, ?installed, "public key installed"),
        Err(err) => {
            tracing::warn!(host = %host, port, error = %err, "public key install failed");
        }
    }
    result
}

/// [`SCRIPT`] for `key`. What it embeds is limited to characters that mean
/// nothing inside single quotes.
fn install_script(key: &PublicKey) -> Result<String, InstallError> {
    let unusable = || InstallError::failed("the public key cannot be written as a line of text");
    let bare = PublicKey::new(key.key_data().clone(), "")
        .to_openssh()
        .map_err(|_| unusable())?;
    let (kind, blob) = bare.trim().split_once(' ').ok_or_else(unusable)?;
    let plain = |text: &str, extra: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
    };
    if !plain(kind, "-.@") || !plain(blob, "+/=") {
        return Err(unusable());
    }
    let comment = plain_comment(key.comment().as_str_lossy());
    Ok(format!("t='{kind}' b='{blob}' c='{comment}'\n{SCRIPT}"))
}

fn plain_comment(comment: &str) -> String {
    let plain = |c: char| match c {
        'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | '_' | '-' | '@' => c,
        _ => '_',
    };
    comment.chars().take(MAX_COMMENT).map(plain).collect()
}

/// The result line's meaning; `None` without one. Nothing else the server
/// prints is passed on.
fn parse_result(output: &[u8]) -> Option<Result<Installed, InstallError>> {
    let output = String::from_utf8_lossy(output);
    let result = output
        .lines()
        .rev()
        .find_map(|line| line.trim_end().strip_prefix(MARKER))?;
    let reason = match result {
        "added" => return Some(Ok(Installed::Added)),
        "present" => return Some(Ok(Installed::AlreadyThere)),
        "failed:home" => "the account has no home directory",
        "failed:directory" => "cannot create ~/.ssh",
        "failed:create" => "cannot create ~/.ssh/authorized_keys",
        "failed:read" => "cannot read ~/.ssh/authorized_keys",
        "failed:write" => "cannot write to ~/.ssh/authorized_keys",
        "failed:full" => "the server's disk is full, or the account is over its quota",
        "failed:check" => "the key is missing from ~/.ssh/authorized_keys after adding it",
        _ => return None,
    };
    Some(Err(InstallError::failed(reason)))
}

/// The hop a proof goes through, dialed as a connect dials it: its
/// connection comes from the window's `supervisor`, and `auth` may ask the
/// user.
pub struct ProofJump<'a> {
    pub supervisor: &'a ConnectionSupervisor,
    pub config: &'a SessionConfig,
    pub auth: &'a HopAuth,
}

/// Why a proof failed.
#[derive(Debug, Error)]
pub enum ProofError {
    /// The server turned the key down. Holds the note about RSA signatures
    /// that explains it, or nothing.
    #[error("the server refused the key{0}")]
    Refused(String),
    /// The server itself was not reached.
    #[error("the jump host could not be used: {0}")]
    JumpHost(TransportError),
    #[error(transparent)]
    Other(#[from] TransportError),
}

/// Tell a refused key apart from the target's other failures.
fn target_error(err: TransportError) -> ProofError {
    match &err {
        TransportError::AuthFailed(reason) => match reason.strip_prefix(KEY_REJECTED) {
            Some(note) => ProofError::Refused(note.into()),
            None => err.into(),
        },
        _ => err.into(),
    }
}

/// Prove that the key at `key_path` signs in to `target`: a new connection,
/// never a pooled one, that offers this key alone and asks for no secret.
/// It is closed again whatever the outcome, and dropping the future ends the
/// dial.
///
/// `verifier` is the target session's own, so an unknown or changed host key
/// may ask the user: like a connect, this can block its thread.
pub async fn verify(
    target: &SessionConfig,
    key_path: &str,
    passphrase: Option<Zeroizing<String>>,
    verifier: HostKeyVerifier,
    jump: Option<ProofJump<'_>>,
) -> Result<(), ProofError> {
    let path = expand_tilde(key_path, std::env::home_dir().as_deref());
    check_key_opens(&path, passphrase.clone()).await?;
    let auth = HopAuth {
        method: AuthMethod::Key { path, passphrase },
        creds: CredentialManager::for_session(&target.id.to_string(), Vec::new()),
        verifier,
        responder: None,
        keepalive: Keepalive::from_options(target.ssh_options.as_ref()),
        compression: target.ssh_options.as_ref().is_some_and(|o| o.compression),
    };
    let dialed = match jump {
        Some(jump) => {
            let hop = dial_jump_host(jump.supervisor, jump.config, jump.auth, target)
                .await
                .map_err(ProofError::JumpHost)?;
            dial_target(&hop, jump.config, target, &auth).await
        }
        None if target.jump_session_id.is_some() => {
            return Err(TransportError::ConnectionFailed(format!(
                "session '{}' has a jump host, which the check was not given",
                target.name
            ))
            .into());
        }
        None => dial_direct(&hop_params(target)?, &auth).await,
    };
    let conn = dialed.map_err(target_error)?;
    // The proof is made: a server that hangs up first is fine.
    let _ = conn.disconnect().await;
    tracing::info!(session = target.id, "the key signs in");
    Ok(())
}

/// The auth chain would look a missing passphrase up and report the miss as
/// a cancel; here it is a failure, found before anything is dialed.
async fn check_key_opens(
    path: &str,
    passphrase: Option<Zeroizing<String>>,
) -> Result<(), TransportError> {
    let path = path.to_string();
    let checked = tokio::task::spawn_blocking(move || key_opens(Path::new(&path), passphrase));
    checked
        .await
        .unwrap_or_else(|err| Err(err.to_string()))
        .map_err(TransportError::AuthFailed)
}

fn key_opens(path: &Path, passphrase: Option<Zeroizing<String>>) -> Result<(), String> {
    let given = passphrase.map(|p| Zeroizing::new(p.as_bytes().to_vec()));
    match unlock(path, given.as_ref()) {
        Ok(_) => Ok(()),
        Err(KeyError::Locked) if given.is_none() => {
            Err("the key file is encrypted and no passphrase was given".into())
        }
        Err(KeyError::Locked) => Err("the passphrase does not open the key file".into()),
        // It names the path itself.
        Err(err @ KeyError::Io { .. }) => Err(format!("cannot use the key file {err}")),
        Err(err) => Err(format!("cannot use the key file {}: {err}", path.display())),
    }
}

#[cfg(test)]
mod tests;
