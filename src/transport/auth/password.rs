//! A password session's sign-in (doc 04 §Password sessions): the saved
//! password first, else keys that need no typing, else the user; and the
//! saved entry replaced once a corrected password has worked.

use russh::client::{AuthResult, Handle, Prompt};
use russh::keys::ssh_key::public::KeyData;
use russh::keys::{PublicKey, load_secret_key};
use russh::{MethodKind, MethodSet};
use zeroize::Zeroizing;

use super::{AuthConfig, AuthMethodKind, Challenge, ChallengeResponder, Step, offer_key, rsa_hash};
use crate::transport::connection::AppClientHandler;
use crate::transport::credentials::{CredentialError, CredentialManager, SavedSecret};

/// Keys offered before the password: sshd counts each against
/// `MaxAuthTries` (6), which the password and its retry must fit in too.
const MAX_KEYS: usize = 3;

type Secret = Zeroizing<Vec<u8>>;

pub(super) struct SessionPassword<'a> {
    credentials: &'a CredentialManager,
    responder: Option<&'a ChallengeResponder>,
    /// What the server said it accepts, updated by every rejection.
    offered: MethodSet,
    saved: Option<SavedSecret>,
    /// The saved or asked-for password was sent; it is never sent again.
    spent: bool,
    /// The server rejected the saved password.
    stale: bool,
    /// What the user typed in its place, once the server accepted it.
    correction: Option<Secret>,
    exchange: ExchangeLog,
}

/// The single-password rounds of the current keyboard-interactive exchange.
#[derive(Default)]
struct ExchangeLog {
    rounds: usize,
    /// [`SessionPassword`] answered one itself.
    answered: bool,
    /// What the user typed at the others.
    typed: Vec<Secret>,
}

enum Sent {
    Accepted,
    /// Right, but the server wants another method as well.
    Partial,
    Rejected,
}

impl<'a> SessionPassword<'a> {
    pub fn new(config: &'a AuthConfig<'_>) -> Self {
        Self {
            credentials: config.credentials,
            responder: config.challenge_responder.as_ref(),
            offered: MethodSet::empty(),
            saved: None,
            spent: false,
            stale: false,
            correction: None,
            exchange: ExchangeLog::default(),
        }
    }

    pub fn offers(&self, method: MethodKind) -> bool {
        self.offered.contains(&method)
    }

    /// Everything before keyboard-interactive. `unused` loses the key
    /// methods that were tried.
    pub async fn authenticate(
        &mut self,
        handle: &mut Handle<AppClientHandler>,
        username: &str,
        unused: &mut Vec<AuthMethodKind>,
    ) -> Result<Step, String> {
        // Asks what the server offers, as OpenSSH does. Its answer to a
        // password would not do: a server may drop a method it has just
        // rejected, which then reads as never offered.
        let probe = handle
            .authenticate_none(username)
            .await
            .map_err(|e| format!("query methods: {e}"))?;
        if self.note(probe).is_accepted() {
            return Ok(Step::Accepted);
        }
        self.saved = self.credentials.lookup_saved("password");
        if self.saved.is_none() && self.try_keys(handle, username, unused).await {
            return Ok(Step::Accepted);
        }
        if self.offers(MethodKind::Password) {
            self.try_password(handle, username).await
        } else {
            Err(format!(
                "not offered by the server, which accepts {}",
                method_names(&self.offered)
            ))
        }
    }

    fn note(&mut self, result: AuthResult) -> Sent {
        match result {
            AuthResult::Success => Sent::Accepted,
            AuthResult::Failure {
                remaining_methods,
                partial_success,
            } => {
                self.offered = remaining_methods;
                if partial_success {
                    Sent::Partial
                } else {
                    Sent::Rejected
                }
            }
        }
    }

    /// Offer the agent's keys, then the default key files, up to
    /// [`MAX_KEYS`] and while the server takes keys.
    async fn try_keys(
        &mut self,
        handle: &mut Handle<AppClientHandler>,
        username: &str,
        unused: &mut Vec<AuthMethodKind>,
    ) -> bool {
        if !self.offers(MethodKind::PublicKey) {
            return false;
        }
        let identities = self.credentials.identities();
        let mut tried: Vec<KeyData> = Vec::new();
        let mut is_new = |key: &PublicKey| {
            let new = !tried.contains(key.key_data());
            if new {
                tried.push(key.key_data().clone());
            }
            new
        };
        let mut budget = MAX_KEYS;

        if let Ok(mut agent) = identities.open_agent().await {
            unused.retain(|method| *method != AuthMethodKind::Agent);
            for key in agent.keys {
                if budget == 0 {
                    return false;
                }
                if !is_new(&key) {
                    continue;
                }
                budget -= 1;
                let Ok(hash_alg) = rsa_hash(handle).await else {
                    return false;
                };
                let result = handle
                    .authenticate_publickey_with(username, key, hash_alg, &mut agent.client)
                    .await;
                match result.map(|result| self.note(result)) {
                    Ok(Sent::Accepted) => return true,
                    Ok(Sent::Partial) => return false,
                    Ok(Sent::Rejected) if !self.offers(MethodKind::PublicKey) => return false,
                    // An `Err` is the agent declining to sign.
                    Ok(Sent::Rejected) | Err(_) => {}
                }
            }
        }
        for path in identities.key_files() {
            if budget == 0 {
                return false;
            }
            // Missing, unreadable or encrypted: not a key to try unasked.
            let Ok(key) = load_secret_key(path, None) else {
                continue;
            };
            if !is_new(key.public_key()) {
                continue;
            }
            budget -= 1;
            unused.retain(|method| *method != AuthMethodKind::PublicKey);
            match offer_key(handle, username, key).await {
                Ok(result) => match self.note(result) {
                    Sent::Accepted => return true,
                    Sent::Partial => return false,
                    Sent::Rejected if !self.offers(MethodKind::PublicKey) => return false,
                    Sent::Rejected => {}
                },
                Err(_) => return false,
            }
        }
        false
    }

    /// Send the password, re-prompting once if it is wrong.
    async fn try_password(
        &mut self,
        handle: &mut Handle<AppClientHandler>,
        username: &str,
    ) -> Result<Step, String> {
        let Some(secret) = self.take_password() else {
            return Ok(Step::Cancelled);
        };
        match self.send(handle, username, &secret).await? {
            Sent::Accepted => return Ok(Step::Accepted),
            Sent::Partial => return Err(self.wants_more()),
            Sent::Rejected => self.stale = self.saved.is_some(),
        }
        if !self.offers(MethodKind::Password) && self.offers(MethodKind::KeyboardInteractive) {
            return Err("rejected".into());
        }
        let Some(responder) = self.responder else {
            return Err("rejected, no re-prompt available".into());
        };
        let Some(answers) = responder(&Challenge::own("Password (retry): ", None)) else {
            return Ok(Step::Cancelled);
        };
        let Some(answer) = answers.first() else {
            return Err("rejected".into());
        };
        let answer = Zeroizing::new(answer.as_bytes().to_vec());
        match self.send(handle, username, &answer).await? {
            Sent::Accepted => {
                self.correction = Some(answer);
                self.save_correction();
                Ok(Step::Accepted)
            }
            Sent::Partial => {
                self.correction = Some(answer);
                Err(self.wants_more())
            }
            Sent::Rejected => Err("rejected after retry".into()),
        }
    }

    async fn send(
        &mut self,
        handle: &mut Handle<AppClientHandler>,
        username: &str,
        password: &Secret,
    ) -> Result<Sent, String> {
        // russh wipes the string it makes of this.
        let result = handle
            .authenticate_password(username, String::from_utf8_lossy(password))
            .await
            .map_err(|e| format!("password auth: {e}"))?;
        Ok(self.note(result))
    }

    fn wants_more(&self) -> String {
        format!(
            "accepted, but the server also requires {}",
            method_names(&self.offered)
        )
    }

    /// The saved password, else the one the user types now; `None` when
    /// they cancelled.
    fn take_password(&mut self) -> Option<Secret> {
        self.spent = true;
        match &self.saved {
            Some(saved) => Some(saved.secret.clone()),
            None => self.credentials.ask("password"),
        }
    }

    pub fn exchange_started(&mut self) {
        self.exchange = ExchangeLog::default();
    }

    /// The answers to one round, `None` when the user cancelled: the
    /// session's password if this is the exchange's first round and asks
    /// for nothing else ([`asks_password`]), otherwise whatever the user
    /// enters.
    pub fn answer_round(
        &mut self,
        challenge: &Challenge,
        asks_password: bool,
        responder: &ChallengeResponder,
    ) -> Option<Vec<Zeroizing<String>>> {
        self.exchange.rounds += 1;
        if asks_password && self.exchange.rounds == 1 && !self.spent {
            let secret = self.take_password()?;
            self.exchange.answered = true;
            let answer = String::from_utf8_lossy(&secret).into_owned();
            return Some(vec![Zeroizing::new(answer)]);
        }
        let answers = responder(challenge)?;
        if asks_password && let Some(answer) = answers.first() {
            let answer = Zeroizing::new(answer.as_bytes().to_vec());
            self.exchange.typed.push(answer);
        }
        Some(answers)
    }

    /// Whether the user should get an exchange of their own: this one was
    /// answered with the session's password.
    pub fn exchange_rejected(&mut self, remaining: MethodSet) -> bool {
        self.offered = remaining;
        let ours = self.exchange.answered;
        self.stale |= ours && self.saved.is_some();
        ours && self.offers(MethodKind::KeyboardInteractive)
    }

    /// A typed password corrects the saved one only once the server has
    /// rejected that: within one exchange, a second password prompt may ask
    /// for a second factor, even in the same words. Two typed passwords
    /// leave it open which one the saved entry stands for.
    pub fn exchange_accepted(&mut self) {
        let mut typed = std::mem::take(&mut self.exchange).typed;
        if self.stale && self.correction.is_none() && typed.len() == 1 {
            self.correction = typed.pop();
        }
        self.save_correction();
    }

    /// Put an accepted correction where the saved password came from.
    fn save_correction(&self) {
        let (Some(saved), Some(correction)) = (&self.saved, &self.correction) else {
            return;
        };
        if saved.secret == *correction {
            return;
        }
        match self.credentials.replace(saved, "password", correction) {
            Ok(true) => tracing::info!(
                session = %self.credentials.session_id(),
                "the saved password was replaced with the corrected one"
            ),
            // Changed or deleted while this connect was running.
            Ok(false) => {}
            // A read-only source (Bitwarden) stays as it is.
            Err(CredentialError::Unavailable(_)) => {}
            Err(err) => tracing::warn!(
                session = %self.credentials.session_id(),
                error = %err,
                "the corrected password was not saved"
            ),
        }
    }
}

impl Sent {
    fn is_accepted(&self) -> bool {
        matches!(self, Self::Accepted)
    }
}

/// Words that make a hidden "password" prompt ask for something else: a
/// one-time code, or a new password.
const OTHER_SECRETS: [&str; 16] = [
    "otp",
    "totp",
    "hotp",
    "oath",
    "2fa",
    "mfa",
    "onetime",
    "token",
    "code",
    "passcode",
    "verification",
    "pin",
    "sms",
    "new",
    "retype",
    "change",
];

/// Whether a round asks for the account's password and nothing else. Takes
/// the prompts as sent: a shortened one may have lost the word that says
/// otherwise.
pub(super) fn asks_password(prompts: &[Prompt]) -> bool {
    matches!(prompts, [prompt] if is_password_prompt(prompt))
}

/// Whether `prompt` asks, hidden, for the account's password.
fn is_password_prompt(prompt: &Prompt) -> bool {
    let text = prompt.prompt.to_lowercase();
    let words: Vec<&str> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    !prompt.echo
        && text.contains("password")
        && !words.iter().any(|word| OTHER_SECRETS.contains(word))
        && !words.windows(2).any(|pair| pair == ["one", "time"])
}

fn method_names(methods: &MethodSet) -> String {
    if methods.is_empty() {
        return "no further method".into();
    }
    let names: Vec<&str> = methods.iter().map(<&str>::from).collect();
    names.join(", ")
}

#[cfg(test)]
mod tests;
