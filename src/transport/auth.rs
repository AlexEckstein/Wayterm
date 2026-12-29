//! The authentication chain (doc 04 §Authentication):
//! agent → key → password → keyboard-interactive. A failing method falls
//! through to the next; running out of methods is a clean `Failed`.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use russh::client::{AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{
    Algorithm, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, decode_secret_key,
};
use russh::{MethodKind, MethodSet};
use zeroize::Zeroizing;

use crate::transport::connection::AppClientHandler;
use crate::transport::credentials::CredentialManager;
use crate::transport::keys::read_text;
use crate::transport::types::TransportError;

mod challenge;
mod identities;
mod password;
pub use challenge::{Asker, Challenge, ChallengePrompt, ChallengeResponder};
pub use identities::Identities;
use password::{SessionPassword, asks_password};

/// An auth method, as reported in [`AuthOutcome::Failed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthMethodKind {
    Agent,
    PublicKey,
    Password,
    KeyboardInteractive,
}

impl fmt::Display for AuthMethodKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Agent => "agent",
            Self::PublicKey => "publickey",
            Self::Password => "password",
            Self::KeyboardInteractive => "keyboard-interactive",
        })
    }
}

#[derive(Debug)]
pub enum AuthOutcome {
    Success,
    /// Every method failed. `methods_remaining` lists the ones the session
    /// does not use. One missing from it did not sign in: the server
    /// rejected it or does not offer it, or it failed before it was sent.
    Failed {
        reason: String,
        methods_remaining: Vec<AuthMethodKind>,
    },
    /// The user cancelled a prompt.
    Cancelled,
}

/// What the chain may try; absent fields skip their method.
pub struct AuthConfig<'a> {
    /// Where the password comes from when the chain gets to it, and which
    /// agent and default keys the session may use.
    pub credentials: &'a CredentialManager,
    pub key_path: Option<String>,
    pub key_passphrase: Option<Zeroizing<Vec<u8>>>,
    pub try_agent: bool,
    pub try_password: bool,
    pub try_keyboard_interactive: bool,
    /// Answers the server's rounds, and the wrong-password re-prompt.
    pub challenge_responder: Option<ChallengeResponder>,
}

impl fmt::Debug for AuthConfig<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = |set: bool| if set { "[REDACTED]" } else { "None" };
        f.debug_struct("AuthConfig")
            .field("credentials", &self.credentials)
            .field("key_path", &self.key_path)
            .field("key_passphrase", &redacted(self.key_passphrase.is_some()))
            .field("try_agent", &self.try_agent)
            .field("try_password", &self.try_password)
            .field("try_keyboard_interactive", &self.try_keyboard_interactive)
            .field(
                "challenge_responder",
                &self.challenge_responder.as_ref().map(|_| "<closure>"),
            )
            .finish()
    }
}

/// How a chain's failure reason starts when the server turned the session's
/// key down. A note about RSA signatures may follow.
pub(crate) const KEY_REJECTED: &str = "publickey: server rejected key";

/// Run the chain (doc 04 §Authentication). Failure reasons name the method and never
/// contain a credential.
///
/// A password session looks its password up, or asks for it, only when the
/// chain gets there; those calls block, as the responder does.
pub async fn authenticate_chain(
    handle: &mut Handle<AppClientHandler>,
    username: &str,
    config: &AuthConfig<'_>,
) -> Result<AuthOutcome, TransportError> {
    let mut unused = Vec::new();
    let mut last_reason = String::new();

    if config.try_agent {
        match try_agent_auth(handle, username, config.credentials.identities()).await {
            Ok(true) => return Ok(AuthOutcome::Success),
            Ok(false) => last_reason = "agent: no identity accepted by server".into(),
            Err(reason) => last_reason = format!("agent: {reason}"),
        }
    } else {
        unused.push(AuthMethodKind::Agent);
    }

    if let Some(key_path) = &config.key_path {
        match try_key_auth(handle, username, key_path, config.key_passphrase.as_ref()).await {
            Ok(KeyAnswer::Accepted) => return Ok(AuthOutcome::Success),
            Ok(KeyAnswer::Rejected(note)) => last_reason = format!("{KEY_REJECTED}{note}"),
            Err(reason) => last_reason = format!("publickey: {reason}"),
        }
    } else {
        unused.push(AuthMethodKind::PublicKey);
    }

    let mut password = None;
    if config.try_password {
        let mut session = SessionPassword::new(config);
        let asks_next = config.try_keyboard_interactive && config.challenge_responder.is_some();
        let signed_in = session.authenticate(handle, username, &mut unused, asks_next);
        match signed_in.await {
            Ok(Step::Accepted) => return Ok(AuthOutcome::Success),
            Ok(Step::Cancelled) => return Ok(AuthOutcome::Cancelled),
            Err(reason) => last_reason = format!("password: {reason}"),
        }
        password = Some(session);
    } else {
        unused.push(AuthMethodKind::Password);
    }
    // A password session knows what the server offers; the others just try.
    let kbd_offered = password
        .as_ref()
        .is_none_or(|p| p.offers(MethodKind::KeyboardInteractive));

    match (config.try_keyboard_interactive, &config.challenge_responder) {
        (true, Some(_)) if !kbd_offered => {}
        (true, Some(responder)) => loop {
            match try_keyboard_interactive_auth(handle, username, responder, password.as_mut())
                .await
            {
                Ok(Step::Accepted) => return Ok(AuthOutcome::Success),
                Ok(Step::Cancelled) => return Ok(AuthOutcome::Cancelled),
                Err(reason) => last_reason = format!("keyboard-interactive: {reason}"),
            }
            let Some(session) = password.as_mut().filter(|p| p.retry_due()) else {
                break;
            };
            match session.retry(handle, username).await {
                Ok(Step::Accepted) => return Ok(AuthOutcome::Success),
                Ok(Step::Cancelled) => return Ok(AuthOutcome::Cancelled),
                Err(reason) => last_reason = format!("password: {reason}"),
            }
            // The right password may have been the first of several factors.
            if !(session.corrected() && session.offers(MethodKind::KeyboardInteractive)) {
                break;
            }
        },
        (true, None) => {
            unused.push(AuthMethodKind::KeyboardInteractive);
            last_reason = "keyboard-interactive: no challenge responder configured".into();
        }
        (false, _) => unused.push(AuthMethodKind::KeyboardInteractive),
    }

    if last_reason.is_empty() {
        last_reason = "no authentication methods available".into();
    }
    if let Some(password) = &password {
        last_reason.push_str(password.lockout_note());
    }
    Ok(AuthOutcome::Failed {
        reason: last_reason,
        methods_remaining: unused,
    })
}

/// How a method ended, when it did not fail. A cancelled prompt aborts the
/// whole chain; a failure falls through.
enum Step {
    Accepted,
    Cancelled,
}

/// Which keys to offer, in order, each with the hash an RSA key signs with:
/// never SHA-1 (doc 04 §RSA signatures).
struct Offers<K> {
    attempts: Vec<(K, Option<HashAlg>)>,
    /// Why an RSA key may have failed, to end the failure reason with.
    note: &'static str,
}

const SHA1_ONLY: &str =
    "; the server takes RSA keys only with SHA-1 signatures (ssh-rsa), which Wayterm does not make";
const SHA2_UNCONFIRMED: &str = "; the server does not say which RSA signatures it takes, and \
     Wayterm does not make SHA-1 ones (ssh-rsa)";

async fn plan_offers<K: Clone>(
    handle: &Handle<AppClientHandler>,
    keys: Vec<K>,
    algorithm: fn(&K) -> Algorithm,
) -> Result<Offers<K>, String> {
    let is_rsa = |key: &&K| algorithm(key).is_rsa();
    let (hashes, note): (&[HashAlg], _) = if !keys.iter().any(|key| is_rsa(&key)) {
        (&[], "")
    } else {
        let best = handle.best_supported_rsa_hash().await;
        match best.map_err(|e| format!("best_supported_rsa_hash: {e}"))? {
            Some(Some(HashAlg::Sha256)) => (&[HashAlg::Sha256], ""),
            Some(Some(_)) => (&[HashAlg::Sha512], ""),
            Some(None) => {
                tracing::info!("RSA keys skipped{SHA1_ONLY}");
                (&[], SHA1_ONLY)
            }
            None => (&[HashAlg::Sha512, HashAlg::Sha256], SHA2_UNCONFIRMED),
        }
    };
    let mut attempts: Vec<_> = keys
        .iter()
        .filter(|key| !is_rsa(key) || !hashes.is_empty())
        .map(|key| {
            (
                key.clone(),
                hashes.first().copied().filter(|_| is_rsa(&key)),
            )
        })
        .collect();
    // Second hashes come last: the server counts every attempt, and may
    // hang up before a key that has not had its first.
    for hash in hashes.iter().skip(1) {
        let rsa = keys.iter().filter(is_rsa);
        attempts.extend(rsa.map(|key| (key.clone(), Some(*hash))));
    }
    Ok(Offers { attempts, note })
}

/// Why a key sign-in failed although the server accepted the key.
const WANTS_ANOTHER_FACTOR: &str = "the server takes the key but wants another factor too";

/// Try each key the agent holds while the server takes keys; `Ok(false)` if
/// all are rejected.
async fn try_agent_auth(
    handle: &mut Handle<AppClientHandler>,
    username: &str,
    identities: &Identities,
) -> Result<bool, String> {
    let mut agent = identities.open_agent().await?;
    let offers = plan_offers(handle, agent.keys, PublicKey::algorithm).await?;
    let mut key_taken = false;
    for (key, hash_alg) in offers.attempts {
        let signed = handle
            .authenticate_publickey_with(username, key, hash_alg, &mut agent.client)
            .await;
        match signed {
            Ok(AuthResult::Success) => return Ok(true),
            Ok(AuthResult::Failure {
                remaining_methods,
                partial_success,
            }) => {
                key_taken |= partial_success;
                // A server that wants a second key lists publickey again.
                if !remaining_methods.contains(&MethodKind::PublicKey) {
                    break;
                }
            }
            // The agent declined to sign.
            Err(_) => {}
        }
    }
    if key_taken {
        return Err(WANTS_ANOTHER_FACTOR.into());
    }
    if offers.note.is_empty() {
        return Ok(false);
    }
    Err(format!("no identity accepted by server{}", offers.note))
}

/// Load a private key file. Only a regular file of a key's size is read: the
/// path may name a FIFO, which would hold the dial, or a device that never
/// ends.
fn load_key(path: &Path, passphrase: Option<&str>) -> Result<PrivateKey, russh::keys::Error> {
    decode_secret_key(&read_text(path)?, passphrase)
}

enum KeyAnswer {
    Accepted,
    /// With [`Offers::note`].
    Rejected(&'static str),
}

async fn try_key_auth(
    handle: &mut Handle<AppClientHandler>,
    username: &str,
    key_path: &str,
    passphrase: Option<&Zeroizing<Vec<u8>>>,
) -> Result<KeyAnswer, String> {
    let passphrase = passphrase.map(|p| Zeroizing::new(String::from_utf8_lossy(p).into_owned()));
    let key = load_key(
        Path::new(key_path),
        passphrase.as_deref().map(String::as_str),
    )
    .map_err(|e| format!("load key {key_path}: {e}"))?;
    let offers = plan_offers(handle, vec![Arc::new(key)], |key| key.algorithm()).await?;
    if offers.attempts.is_empty() {
        return Err(format!("key not offered{}", offers.note));
    }
    for (key, hash_alg) in offers.attempts {
        match offer_key(handle, username, key, hash_alg).await? {
            AuthResult::Success => return Ok(KeyAnswer::Accepted),
            AuthResult::Failure {
                partial_success: true,
                ..
            } => return Err(WANTS_ANOTHER_FACTOR.into()),
            AuthResult::Failure {
                remaining_methods, ..
            } if !remaining_methods.contains(&MethodKind::PublicKey) => break,
            AuthResult::Failure { .. } => {}
        }
    }
    Ok(KeyAnswer::Rejected(offers.note))
}

async fn offer_key(
    handle: &mut Handle<AppClientHandler>,
    username: &str,
    key: Arc<PrivateKey>,
    hash_alg: Option<HashAlg>,
) -> Result<AuthResult, String> {
    let key = PrivateKeyWithHashAlg::new(key, hash_alg);
    handle
        .authenticate_publickey(username, key)
        .await
        .map_err(|e| format!("publickey auth: {e}"))
}

/// Run keyboard-interactive. When the session's own password answered a
/// failed exchange, the user gets one exchange to answer alone.
async fn try_keyboard_interactive_auth(
    handle: &mut Handle<AppClientHandler>,
    username: &str,
    responder: &ChallengeResponder,
    mut password: Option<&mut SessionPassword<'_>>,
) -> Result<Step, String> {
    loop {
        let exchange =
            keyboard_interactive_exchange(handle, username, responder, password.as_deref_mut());
        let remaining = match exchange.await? {
            Exchange::Accepted => return Ok(Step::Accepted),
            Exchange::Cancelled => return Ok(Step::Cancelled),
            Exchange::Rejected(remaining) => remaining,
        };
        let again = password
            .as_mut()
            .is_some_and(|p| p.exchange_rejected(remaining));
        if !again {
            return Err("server rejected responses".into());
        }
    }
}

enum Exchange {
    Accepted,
    Cancelled,
    Rejected(MethodSet),
}

/// Answer `InfoRequest` rounds until the server decides (russh 0.64 drives
/// this from the client side), bounded against a misbehaving server.
async fn keyboard_interactive_exchange(
    handle: &mut Handle<AppClientHandler>,
    username: &str,
    responder: &ChallengeResponder,
    mut password: Option<&mut SessionPassword<'_>>,
) -> Result<Exchange, String> {
    const MAX_ROUNDS: usize = 32;
    let mut response = handle
        .authenticate_keyboard_interactive_start(username, None::<String>)
        .await
        .map_err(|e| format!("kbd-interactive start: {e}"))?;
    if let Some(password) = &mut password {
        password.exchange_started();
    }
    for _ in 0..MAX_ROUNDS {
        let (name, instructions, prompts) = match response {
            KeyboardInteractiveAuthResponse::Success => {
                if let Some(password) = &mut password {
                    password.exchange_accepted();
                }
                return Ok(Exchange::Accepted);
            }
            KeyboardInteractiveAuthResponse::Failure {
                remaining_methods, ..
            } => return Ok(Exchange::Rejected(remaining_methods)),
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => (name, instructions, prompts),
        };
        let challenge = Challenge::from_server(&name, &instructions, &prompts)?;
        // russh cannot abort a round mid-flow, so a cancel stops answering.
        let answers = if prompts.is_empty() {
            // Nothing to ask (sshd with PAM ends its exchange this way), but
            // the server waits for the empty answer (RFC 4256 §3.4).
            Some(Vec::new())
        } else if let Some(password) = &mut password {
            password.answer_round(&challenge, asks_password(&prompts), responder)
        } else {
            responder(&challenge)
        };
        let Some(mut answers) = answers else {
            return Ok(Exchange::Cancelled);
        };
        // russh takes plain strings and does not wipe them. Moved rather
        // than copied, so there is no second copy.
        let answers = answers.iter_mut().map(|a| std::mem::take(&mut **a));
        response = handle
            .authenticate_keyboard_interactive_respond(answers.collect())
            .await
            .map_err(|e| format!("kbd-interactive respond: {e}"))?;
    }
    Err("too many challenge rounds".into())
}

#[cfg(test)]
mod tests;
