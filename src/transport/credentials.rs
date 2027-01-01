//! Credential sources and the chain over them (doc 05): keyring →
//! Bitwarden (when enabled) → prompt, first hit wins. Secrets are
//! `Zeroizing<Vec<u8>>` and are never logged, `Debug`-printed, or written
//! to SQLite.

use std::fmt;
use std::sync::Arc;

use zeroize::Zeroizing;

use crate::transport::auth::Identities;

mod bitwarden;
pub use bitwarden::{
    BITWARDEN_TIMEOUT, BitwardenSource, BitwardenStatus, bitwarden_item_name, bitwarden_status,
    classify_bitwarden_status,
};
mod chain;
pub use chain::{
    KEYRING_LOCKED_HINT, KEYRING_UNAVAILABLE_HINT, credential_sources, prompt_instructions,
    prompt_label, prompt_source, saved_sources,
};
mod forget;
pub use forget::forget_session_secrets;
mod keyring;
pub use keyring::{KeyringSource, KeyringTrouble, UnlockOnce};
mod saved;
pub use saved::{SavedCredential, SavedCredentials};

/// The secret types (doc 05 §Credential chain), each the `secret_type`
/// attribute of a keyring item. The values are stored in users' keyrings, so
/// changing one orphans what was saved under it.
pub mod secret_types {
    pub const PASSWORD: &str = "password";
    pub const KEY_PASSPHRASE: &str = "key_passphrase";
    pub const VNC_PASSWORD: &str = "vnc_password";
    pub const RDP_PASSWORD: &str = "rdp_password";

    /// All of them: what a session can have in the keyring.
    pub const ALL: [&str; 4] = [PASSWORD, KEY_PASSPHRASE, VNC_PASSWORD, RDP_PASSWORD];
}

/// One place credentials can come from, consulted in priority order.
pub trait CredentialSource: Send + Sync {
    /// `None` when the source has nothing (or the user cancelled a prompt).
    fn lookup(&self, session_id: &str, secret_type: &str) -> Option<Zeroizing<Vec<u8>>>;

    /// Persist a credential the user chose to save. Sources that cannot
    /// store report [`CredentialError::Unavailable`].
    fn store(
        &self,
        _session_id: &str,
        _session_name: &str,
        _secret_type: &str,
        _secret: &Zeroizing<Vec<u8>>,
    ) -> Result<(), CredentialError> {
        Err(CredentialError::Unavailable(format!(
            "{} cannot store credentials",
            self.source_name()
        )))
    }

    /// Whether a lookup asks the user.
    fn interactive(&self) -> bool {
        false
    }

    /// Replace `old`, which a lookup found here, unless it has been changed
    /// or deleted since; whether it was replaced. Sources that cannot store
    /// report [`CredentialError::Unavailable`].
    fn replace(
        &self,
        _session_id: &str,
        _secret_type: &str,
        _old: &Zeroizing<Vec<u8>>,
        _new: &Zeroizing<Vec<u8>>,
    ) -> Result<bool, CredentialError> {
        Err(CredentialError::Unavailable(format!(
            "{} cannot replace credentials",
            self.source_name()
        )))
    }

    /// Name for diagnostics — never a secret.
    fn source_name(&self) -> &str;
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("credential source unavailable: {0}")]
    Unavailable(String),
    #[error("credential store error: {0}")]
    StoreError(String),
    /// The secret was stored, but clearing older entries failed.
    #[error("an entry under an earlier session name may remain: {0}")]
    StaleEntry(String),
    #[error("it is no longer in the keyring")]
    Missing,
}

/// `(session_id, secret_type) -> secret`; `None` = the user cancelled.
pub type PromptFn = Arc<dyn Fn(&str, &str) -> Option<Zeroizing<Vec<u8>>> + Send + Sync>;

/// Interactive source: the GTK dialog in the app, a closure in tests.
pub struct PromptSource {
    prompt: PromptFn,
}

impl PromptSource {
    pub fn new(prompt: PromptFn) -> Self {
        Self { prompt }
    }
}

impl CredentialSource for PromptSource {
    fn lookup(&self, session_id: &str, secret_type: &str) -> Option<Zeroizing<Vec<u8>>> {
        (self.prompt)(session_id, secret_type)
    }

    fn interactive(&self) -> bool {
        true
    }

    fn source_name(&self) -> &str {
        "prompt"
    }
}

/// Session id where no saved session exists (the [`CredentialManager`]
/// default). The keyring never stores or serves secrets under it: every
/// id-less connect would otherwise share one entry.
pub const LIVE_CONNECT_SESSION_ID: &str = "_live_connect";

/// A secret found without asking the user, and the source that had it.
pub struct SavedSecret {
    pub secret: Zeroizing<Vec<u8>>,
    source: usize,
}

/// Sources in priority order; the first hit wins.
pub struct CredentialManager {
    sources: Vec<Box<dyn CredentialSource>>,
    session_id: String,
    identities: Identities,
}

impl CredentialManager {
    /// A manager for no saved session ([`LIVE_CONNECT_SESSION_ID`]).
    pub fn new(sources: Vec<Box<dyn CredentialSource>>) -> Self {
        Self::for_session(LIVE_CONNECT_SESSION_ID, sources)
    }

    /// A manager for saved session `session_id`; the SSH auth chain looks
    /// secrets up under [`Self::session_id`].
    pub fn for_session(session_id: &str, sources: Vec<Box<dyn CredentialSource>>) -> Self {
        Self {
            sources,
            session_id: session_id.to_string(),
            identities: Identities::default(),
        }
    }

    /// Let the session sign in with `identities`; without this it has no
    /// agent and no default key files.
    pub fn with_identities(mut self, identities: Identities) -> Self {
        self.identities = identities;
        self
    }

    pub fn identities(&self) -> &Identities {
        &self.identities
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The session's secret from the sources that do not ask the user.
    pub fn lookup_saved(&self, secret_type: &str) -> Option<SavedSecret> {
        self.sources
            .iter()
            .enumerate()
            .filter(|(_, source)| !source.interactive())
            .find_map(|(index, source)| {
                Some(SavedSecret {
                    secret: source.lookup(&self.session_id, secret_type)?,
                    source: index,
                })
            })
    }

    /// Ask the user for the session's secret; `None` when they cancelled.
    pub fn ask(&self, secret_type: &str) -> Option<Zeroizing<Vec<u8>>> {
        self.sources
            .iter()
            .filter(|source| source.interactive())
            .find_map(|source| source.lookup(&self.session_id, secret_type))
    }

    /// Replace `saved` with `secret` in the source it came from; `false`
    /// when that no longer holds `saved`.
    pub fn replace(
        &self,
        saved: &SavedSecret,
        secret_type: &str,
        secret: &Zeroizing<Vec<u8>>,
    ) -> Result<bool, CredentialError> {
        self.sources[saved.source].replace(&self.session_id, secret_type, &saved.secret, secret)
    }

    pub fn lookup(&self, session_id: &str, secret_type: &str) -> Option<Zeroizing<Vec<u8>>> {
        self.sources
            .iter()
            .find_map(|source| source.lookup(session_id, secret_type))
    }

    /// Store in the first source able to; an error other than
    /// `Unavailable` stops the walk.
    pub fn store(
        &self,
        session_id: &str,
        session_name: &str,
        secret_type: &str,
        secret: &Zeroizing<Vec<u8>>,
    ) -> Result<(), CredentialError> {
        for source in &self.sources {
            match source.store(session_id, session_name, secret_type, secret) {
                Err(CredentialError::Unavailable(_)) => continue,
                result => return result,
            }
        }
        Err(CredentialError::Unavailable(
            "no credential source supports storing".into(),
        ))
    }
}

impl fmt::Debug for CredentialManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.sources.iter().map(|s| s.source_name()).collect();
        f.debug_struct("CredentialManager")
            .field("session_id", &self.session_id)
            .field("sources", &names)
            .finish()
    }
}

#[cfg(test)]
pub(crate) mod tests;
