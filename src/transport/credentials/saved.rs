//! The keyring entries Wayterm's lookups can use, for the Settings table
//! (doc 05 §Saved credentials): listed by their attributes, changed or
//! forgotten one item at a time. Nothing here reads a secret.

use std::collections::HashMap;
use std::sync::Arc;

use zeroize::Zeroizing;

use super::CredentialError;
use super::keyring::{APPLICATION, Attributes, KeyringBackend, Oo7Backend, SCHEMA, lock_writes};

/// One keyring item, known by its attributes only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedCredential {
    attributes: Attributes,
}

impl SavedCredential {
    /// The session it was stored for. `None` when another tool stored it by
    /// name only: it then serves every session of that name.
    pub fn session_id(&self) -> Option<&str> {
        self.attribute("session_id")
    }

    /// The session's name when it was stored; a rename leaves it behind.
    pub fn session_name(&self) -> Option<&str> {
        self.attribute("session_name")
    }

    pub fn secret_type(&self) -> &str {
        self.attribute("secret_type").unwrap_or_default()
    }

    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes.get(name).map(String::as_str)
    }
}

/// Every entry of Wayterm's schema, whichever session it belongs to.
#[derive(Clone)]
pub struct SavedCredentials {
    backend: Arc<dyn KeyringBackend>,
}

impl Default for SavedCredentials {
    fn default() -> Self {
        Self::with_backend(Arc::new(Oo7Backend))
    }
}

impl SavedCredentials {
    pub(super) fn with_backend(backend: Arc<dyn KeyringBackend>) -> Self {
        Self { backend }
    }

    pub fn list(&self) -> Result<Vec<SavedCredential>, CredentialError> {
        let items = self
            .backend
            .list(&schema_attributes())
            .map_err(CredentialError::Unavailable)?;
        Ok(items
            .into_iter()
            .map(|attributes| SavedCredential { attributes })
            .collect())
    }

    /// Give `entry` a new secret, without reading the one it holds.
    pub fn change(
        &self,
        entry: &SavedCredential,
        secret: &Zeroizing<Vec<u8>>,
    ) -> Result<(), CredentialError> {
        self.on_entry(|| self.backend.set_secret(&entry.attributes, secret))
    }

    pub fn forget(&self, entry: &SavedCredential) -> Result<(), CredentialError> {
        self.on_entry(|| {
            self.backend
                .delete(&schema_attributes(), &|item| *item == entry.attributes)
        })
    }

    /// Run `write`, which returns how many items it reached, once the
    /// keyring is unlocked: a locked one asks for its password first, and
    /// refusing it changes nothing.
    fn on_entry(&self, write: impl Fn() -> Result<usize, String>) -> Result<(), CredentialError> {
        let _writes = lock_writes();
        self.backend.unlock().map_err(CredentialError::StoreError)?;
        match write().map_err(CredentialError::StoreError)? {
            0 => Err(CredentialError::Missing),
            _ => Ok(()),
        }
    }
}

/// What every item of ours carries, and every lookup asks for.
fn schema_attributes() -> Attributes {
    HashMap::from([
        (oo7::XDG_SCHEMA_ATTRIBUTE.to_string(), SCHEMA.to_string()),
        ("application".to_string(), APPLICATION.to_string()),
    ])
}
