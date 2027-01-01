//! A password session's sign-in (doc 04 §Password sessions): the saved
//! password first, else keys that need no typing, else the user; and the
//! saved entry replaced once a corrected password has worked.

use std::sync::Arc;

use russh::client::{AuthResult, Handle, Prompt};
use russh::keys::ssh_key::public::KeyData;
use russh::keys::{Algorithm, PrivateKey, PublicKey};
use russh::{MethodKind, MethodSet};
use zeroize::Zeroizing;

use super::{
    AuthConfig, AuthMethodKind, Challenge, ChallengeResponder, Step, load_key, offer_key,
    plan_offers,
};
use crate::transport::connection::AppClientHandler;
use crate::transport::credentials::{
    CredentialError, CredentialManager, SavedSecret, secret_types,
};

/// Key offers made before the password, a second hash for an RSA key
/// included: sshd counts each against `MaxAuthTries` (6), which the
/// password and its retry must fit in too.
const MAX_KEYS: usize = 3;

const LOCKOUT: &str =
    "; after several wrong passwords, a server may refuse even the right one for a while";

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
    /// The re-prompt waits for keyboard-interactive, which may ask itself.
    retry_deferred: bool,
    /// Passwords and challenge answers rejected so far.
    rejections: usize,
    /// What the user typed in its place, once the server accepted it.
    correction: Option<Secret>,
    exchange: ExchangeLog,
    /// Why an RSA key may have failed ([`super::Offers::note`]).
    key_note: &'static str,
}

/// A key to offer: one the agent signs with, or a default key file's.
#[derive(Clone)]
enum Candidate {
    Agent(PublicKey),
    File(Arc<PrivateKey>),
}

impl Candidate {
    fn algorithm(&self) -> Algorithm {
        match self {
            Self::Agent(key) => key.algorithm(),
            Self::File(key) => key.algorithm(),
        }
    }
}

/// The single-password rounds of the current keyboard-interactive exchange.
#[derive(Default)]
struct ExchangeLog {
    rounds: usize,
    /// [`SessionPassword`] answered one itself.
    answered: bool,
    /// What the user typed at the others.
    typed: Vec<Secret>,
    rejected: bool,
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
            retry_deferred: false,
            rejections: 0,
            correction: None,
            exchange: ExchangeLog::default(),
            key_note: "",
        }
    }

    pub fn offers(&self, method: MethodKind) -> bool {
        self.offered.contains(&method)
    }

    /// Everything before keyboard-interactive, which follows if `asks_next`
    /// and the server offers it. `unused` loses the key methods that were
    /// tried.
    pub async fn authenticate(
        &mut self,
        handle: &mut Handle<AppClientHandler>,
        username: &str,
        unused: &mut Vec<AuthMethodKind>,
        asks_next: bool,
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
        self.saved = self.credentials.lookup_saved(secret_types::PASSWORD);
        if self.saved.is_none() && self.try_keys(handle, username, unused).await {
            return Ok(Step::Accepted);
        }
        if self.offers(MethodKind::Password) {
            self.try_password(handle, username, asks_next).await
        } else {
            Err(format!(
                "not offered by the server, which accepts {}{}",
                method_names(&self.offered),
                self.key_note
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
    /// [`MAX_KEYS`] offers and while the server takes keys.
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
        let mut keys = Vec::new();
        let mut agent = identities.open_agent().await.ok();
        if let Some(agent) = &mut agent {
            unused.retain(|method| *method != AuthMethodKind::Agent);
            let held = std::mem::take(&mut agent.keys).into_iter();
            keys.extend(held.filter(&mut is_new).map(Candidate::Agent));
        }
        for path in identities.key_files() {
            // Missing, unreadable or encrypted: not a key to try unasked.
            if let Ok(key) = load_key(path, None)
                && is_new(key.public_key())
            {
                keys.push(Candidate::File(Arc::new(key)));
            }
        }

        let Ok(offers) = plan_offers(handle, keys, Candidate::algorithm).await else {
            return false;
        };
        self.key_note = offers.note;
        for (key, hash_alg) in offers.attempts.into_iter().take(MAX_KEYS) {
            let result = match (key, &mut agent) {
                (Candidate::Agent(key), Some(agent)) => {
                    let signed = handle
                        .authenticate_publickey_with(username, key, hash_alg, &mut agent.client)
                        .await;
                    match signed {
                        Ok(result) => result,
                        // The agent declined to sign.
                        Err(_) => continue,
                    }
                }
                (Candidate::Agent(_), None) => continue,
                (Candidate::File(key), _) => {
                    unused.retain(|method| *method != AuthMethodKind::PublicKey);
                    match offer_key(handle, username, key, hash_alg).await {
                        Ok(result) => result,
                        Err(_) => return false,
                    }
                }
            };
            match self.note(result) {
                Sent::Accepted => return true,
                Sent::Partial => self.key_note = "",
                Sent::Rejected => {}
            }
            // A server that wants a second key lists publickey again.
            if !self.offers(MethodKind::PublicKey) {
                return false;
            }
        }
        false
    }

    /// Send the password. If it is wrong, re-prompt once, unless the server
    /// is about to ask: servers lock an account after a few wrong ones.
    async fn try_password(
        &mut self,
        handle: &mut Handle<AppClientHandler>,
        username: &str,
        asks_next: bool,
    ) -> Result<Step, String> {
        let Some(secret) = self.take_password() else {
            return Ok(Step::Cancelled);
        };
        match self.send(handle, username, &secret).await? {
            Sent::Accepted => return Ok(Step::Accepted),
            Sent::Partial => return Err(self.wants_more()),
            Sent::Rejected => self.stale = self.saved.is_some(),
        }
        if self.offers(MethodKind::KeyboardInteractive)
            && (asks_next || !self.offers(MethodKind::Password))
        {
            self.retry_deferred = asks_next;
            return Err("rejected".into());
        }
        self.retry(handle, username).await
    }

    /// Whether keyboard-interactive failed without asking the user anything,
    /// so that the re-prompt is still due.
    pub fn retry_due(&self) -> bool {
        self.retry_deferred
            && self.exchange.rejected
            && self.exchange.rounds == 0
            && self.offers(MethodKind::Password)
    }

    /// Whether the server took what the user typed at the re-prompt.
    pub fn corrected(&self) -> bool {
        self.correction.is_some()
    }

    pub async fn retry(
        &mut self,
        handle: &mut Handle<AppClientHandler>,
        username: &str,
    ) -> Result<Step, String> {
        self.retry_deferred = false;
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
        let sent = self.note(result);
        match sent {
            Sent::Rejected => self.rejections += 1,
            Sent::Accepted | Sent::Partial => self.rejections = 0,
        }
        Ok(sent)
    }

    /// Ends the failure reason after more than one wrong password.
    pub fn lockout_note(&self) -> &'static str {
        match self.rejections {
            0 | 1 => "",
            _ => LOCKOUT,
        }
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
            None => self.credentials.ask(secret_types::PASSWORD),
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
        self.exchange.rejected = true;
        self.rejections += usize::from(self.exchange.rounds > 0);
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
        match self
            .credentials
            .replace(saved, secret_types::PASSWORD, correction)
        {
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
