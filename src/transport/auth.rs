//! The authentication chain (doc 04 §Authentication):
//! agent → key → password → keyboard-interactive. A failing method falls
//! through to the next; running out of methods is a clean `Failed`.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use russh::client::{AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, load_secret_key};
use russh::{MethodKind, MethodSet};
use zeroize::Zeroizing;

use crate::transport::connection::AppClientHandler;
use crate::transport::credentials::CredentialManager;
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
    /// Answers the server's rounds, and the one wrong-password re-prompt.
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
            Ok(true) => return Ok(AuthOutcome::Success),
            Ok(false) => last_reason = "publickey: server rejected key".into(),
            Err(reason) => last_reason = format!("publickey: {reason}"),
        }
    } else {
        unused.push(AuthMethodKind::PublicKey);
    }

    let mut password = None;
    if config.try_password {
        let mut session = SessionPassword::new(config);
        match session.authenticate(handle, username, &mut unused).await {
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
        (true, Some(responder)) => {
            match try_keyboard_interactive_auth(handle, username, responder, password.as_mut())
                .await
            {
                Ok(Step::Accepted) => return Ok(AuthOutcome::Success),
                Ok(Step::Cancelled) => return Ok(AuthOutcome::Cancelled),
                Err(reason) => last_reason = format!("keyboard-interactive: {reason}"),
            }
        }
        (true, None) => {
            unused.push(AuthMethodKind::KeyboardInteractive);
            last_reason = "keyboard-interactive: no challenge responder configured".into();
        }
        (false, _) => unused.push(AuthMethodKind::KeyboardInteractive),
    }

    if last_reason.is_empty() {
        last_reason = "no authentication methods available".into();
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

/// The server's preferred RSA hash, or `None` for non-RSA keys — never a
/// hardcoded algorithm (doc 04).
async fn rsa_hash(handle: &Handle<AppClientHandler>) -> Result<Option<HashAlg>, String> {
    handle
        .best_supported_rsa_hash()
        .await
        .map(Option::flatten)
        .map_err(|e| format!("best_supported_rsa_hash: {e}"))
}

/// Try each key the agent holds; `Ok(false)` if all are rejected.
async fn try_agent_auth(
    handle: &mut Handle<AppClientHandler>,
    username: &str,
    identities: &Identities,
) -> Result<bool, String> {
    let mut agent = identities.open_agent().await?;
    for key in agent.keys {
        let hash_alg = rsa_hash(handle).await?;
        if let Ok(result) = handle
            .authenticate_publickey_with(username, key, hash_alg, &mut agent.client)
            .await
            && result.success()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn try_key_auth(
    handle: &mut Handle<AppClientHandler>,
    username: &str,
    key_path: &str,
    passphrase: Option<&Zeroizing<Vec<u8>>>,
) -> Result<bool, String> {
    let passphrase = passphrase.map(|p| Zeroizing::new(String::from_utf8_lossy(p).into_owned()));
    let key = load_secret_key(
        Path::new(key_path),
        passphrase.as_deref().map(String::as_str),
    )
    .map_err(|e| format!("load key {key_path}: {e}"))?;
    Ok(offer_key(handle, username, key).await?.success())
}

async fn offer_key(
    handle: &mut Handle<AppClientHandler>,
    username: &str,
    key: PrivateKey,
) -> Result<AuthResult, String> {
    let key = PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash(handle).await?);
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
