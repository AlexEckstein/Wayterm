//! The keyring source (doc 05 §Keyring): Wayterm's items in the Secret
//! Service, reached through a backend that the tests replace with an
//! in-memory one.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use zeroize::Zeroizing;

use super::{CredentialError, CredentialSource, LIVE_CONNECT_SESSION_ID};

/// libsecret schema and application id (doc 05);
/// changing either orphans stored credentials.
pub(super) const SCHEMA: &str = "com.alex-eckstein.wayterm.Session";
pub(super) const APPLICATION: &str = "com.alex-eckstein.wayterm";

pub(super) type Attributes = HashMap<String, String>;

/// The identity attribute a keyring search keys on.
pub(super) enum KeyedBy<'a> {
    Id(&'a str),
    Name(&'a str),
}

/// Exact attribute equality, as Secret Service search is — never a
/// substring match.
pub(super) fn search_attributes(key: KeyedBy<'_>, secret_type: &str) -> Attributes {
    let (name, value) = match key {
        KeyedBy::Id(id) => ("session_id", id),
        KeyedBy::Name(session_name) => ("session_name", session_name),
    };
    HashMap::from([
        (oo7::XDG_SCHEMA_ATTRIBUTE.to_string(), SCHEMA.to_string()),
        ("application".to_string(), APPLICATION.to_string()),
        (name.to_string(), value.to_string()),
        ("secret_type".to_string(), secret_type.to_string()),
    ])
}

/// Stored items carry both identities, so either search finds them.
pub(super) fn store_attributes(
    session_id: &str,
    session_name: &str,
    secret_type: &str,
) -> Attributes {
    let mut attributes = search_attributes(KeyedBy::Id(session_id), secret_type);
    attributes.insert("session_name".to_string(), session_name.to_string());
    attributes
}

/// Whether an item may answer for session `session_id`. One stored under
/// another session's id never does: it carries its session's name too, and
/// two sessions may share a name without sharing a host.
pub(super) fn serves(item: &Attributes, session_id: &str) -> bool {
    item.get("session_id")
        .is_none_or(|owner| owner == session_id)
}

pub(super) fn item_label(session_name: &str, secret_type: &str) -> String {
    format!("Wayterm — {session_name} ({secret_type})")
}

/// The keyring operations [`KeyringSource`] needs: oo7 in the app, an
/// in-memory fake in tests. An `Err` carries the backend's reason, never a
/// secret.
pub(super) trait KeyringBackend: Send + Sync {
    /// `Err` when the keyring cannot be opened.
    fn probe(&self) -> Result<(), String>;
    /// The secret of the first item matching every attribute that
    /// [`serves`] `session_id`.
    fn find(
        &self,
        attributes: &Attributes,
        session_id: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, String>;
    /// Whether an item [`Self::find`] would answer from exists, told from
    /// its attributes: the secret is never read.
    fn exists(&self, attributes: &Attributes, session_id: &str) -> Result<bool, String>;
    /// The attributes of every matching item; no secret is read.
    fn list(&self, attributes: &Attributes) -> Result<Vec<Attributes>, String>;
    /// Whether the collection is locked: a search of it may then find
    /// nothing, without an error.
    fn is_locked(&self) -> Result<bool, String>;
    /// Unlock the keyring, which may ask the user for its password. `Err`
    /// when they refuse.
    fn unlock(&self) -> Result<(), String>;
    /// Give the items with exactly these attributes a new secret, without
    /// reading the old one; returns how many there were.
    fn set_secret(&self, attributes: &Attributes, secret: &[u8]) -> Result<usize, String>;
    /// Create or replace the item with exactly these attributes.
    fn create(&self, label: &str, attributes: &Attributes, secret: &[u8]) -> Result<(), String>;
    /// Give each matching item that still holds `old` the secret `new`;
    /// whether any did, or `None` when no item matches.
    fn overwrite(
        &self,
        attributes: &Attributes,
        old: &[u8],
        new: &[u8],
    ) -> Result<Option<bool>, String>;
    /// Delete every matching item whose attributes `doomed` picks; returns
    /// how many there were.
    fn delete(
        &self,
        attributes: &Attributes,
        doomed: &dyn Fn(&Attributes) -> bool,
    ) -> Result<usize, String>;
}

/// The Secret Service over D-Bus, or the portal-backed file keyring when
/// sandboxed (Flatpak) — `oo7::Keyring::new` picks.
pub(super) struct Oo7Backend;

impl Oo7Backend {
    /// Drive one oo7 call to completion on this thread (callers run on the
    /// blocking pool). oo7's tokio backend spawns onto the ambient
    /// runtime, so a thread outside one reports an error instead of
    /// panicking.
    fn run<T, F>(op: impl FnOnce(oo7::Keyring) -> F) -> Result<T, String>
    where
        F: Future<Output = oo7::Result<T>>,
    {
        tokio::runtime::Handle::try_current()
            .map_err(|_| "no tokio runtime on this thread".to_string())?;
        pollster::block_on(async { op(oo7::Keyring::new().await?).await })
            .map_err(|err| err.to_string())
    }
}

impl KeyringBackend for Oo7Backend {
    fn probe(&self) -> Result<(), String> {
        Self::run(|_| async { Ok(()) })
    }

    fn find(
        &self,
        attributes: &Attributes,
        session_id: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
        Self::run(|keyring| async move {
            for item in keyring.search_items(attributes).await? {
                if serves(&item.attributes().await?, session_id) {
                    // oo7 zeroizes its own buffer on drop; this is the
                    // one copy.
                    let secret = item.secret().await?;
                    return Ok(Some(Zeroizing::new(secret.as_bytes().to_vec())));
                }
            }
            Ok(None)
        })
    }

    fn exists(&self, attributes: &Attributes, session_id: &str) -> Result<bool, String> {
        Self::run(|keyring| async move {
            for item in keyring.search_items(attributes).await? {
                if serves(&item.attributes().await?, session_id) {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    fn list(&self, attributes: &Attributes) -> Result<Vec<Attributes>, String> {
        Self::run(|keyring| async move {
            let mut found = Vec::new();
            for item in keyring.search_items(attributes).await? {
                found.push(item.attributes().await?);
            }
            Ok(found)
        })
    }

    fn is_locked(&self) -> Result<bool, String> {
        Self::run(|keyring| async move { keyring.is_locked().await })
    }

    fn unlock(&self) -> Result<(), String> {
        Self::run(|keyring| async move { keyring.unlock().await })
    }

    fn set_secret(&self, attributes: &Attributes, secret: &[u8]) -> Result<usize, String> {
        Self::run(|keyring| async move {
            let mut changed = 0;
            // The search also returns items that carry more than these.
            for item in keyring.search_items(attributes).await? {
                if item.attributes().await? == *attributes {
                    item.set_secret(secret).await?;
                    changed += 1;
                }
            }
            Ok(changed)
        })
    }

    fn create(&self, label: &str, attributes: &Attributes, secret: &[u8]) -> Result<(), String> {
        Self::run(
            |keyring| async move { keyring.create_item(label, attributes, secret, true).await },
        )
    }

    fn overwrite(
        &self,
        attributes: &Attributes,
        old: &[u8],
        new: &[u8],
    ) -> Result<Option<bool>, String> {
        Self::run(|keyring| async move {
            let mut replaced = None;
            for item in keyring.search_items(attributes).await? {
                let current = item.secret().await?.as_bytes() == old;
                if current {
                    item.set_secret(new).await?;
                }
                replaced = Some(current || replaced == Some(true));
            }
            Ok(replaced)
        })
    }

    fn delete(
        &self,
        attributes: &Attributes,
        doomed: &dyn Fn(&Attributes) -> bool,
    ) -> Result<usize, String> {
        Self::run(|keyring| async move {
            let mut deleted = 0;
            for item in keyring.search_items(attributes).await? {
                if doomed(&item.attributes().await?) {
                    item.delete().await?;
                    deleted += 1;
                }
            }
            Ok(deleted)
        })
    }
}

/// Held across each change's keyring calls: a password correction saved by
/// a running connect and a save or Forget in the session dialog would
/// otherwise act on entries the other has just replaced.
static KEYRING_WRITES: Mutex<()> = Mutex::new(());

pub(super) fn lock_writes() -> MutexGuard<'static, ()> {
    KEYRING_WRITES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Why the keyring cannot answer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyringTrouble {
    Unreachable,
    Locked,
}

/// One connect's request to unlock the keyring. The keyring sources of the
/// connect share it, a jump host's among them, so the user is asked at most
/// once.
#[derive(Clone, Debug, Default)]
pub struct UnlockOnce(Arc<AtomicBool>);

impl UnlockOnce {
    /// Whether this is the first time, which it is for one caller only.
    fn first(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }
}

/// The OS keyring (libsecret schema `com.alex-eckstein.wayterm.Session`,
/// doc 05) for one saved session. Lookups key on the session id, then fall
/// back to the session name (items made by other tools), never to an item
/// stored under another session's id; an unreachable keyring is a miss, so
/// the prompt source answers, and for a connect ([`Self::unlocking`]) so is
/// one that stays locked.
#[derive(Clone)]
pub struct KeyringSource {
    session_id: String,
    session_name: String,
    backend: Arc<dyn KeyringBackend>,
    /// Set for a connect, whose lookups unlock a locked keyring.
    unlock: Option<UnlockOnce>,
}

impl KeyringSource {
    pub fn new(session_id: &str, session_name: &str) -> Self {
        Self::with_backend(session_id, session_name, Arc::new(Oo7Backend))
    }

    pub(super) fn with_backend(
        session_id: &str,
        session_name: &str,
        backend: Arc<dyn KeyringBackend>,
    ) -> Self {
        Self {
            session_id: session_id.to_string(),
            session_name: session_name.to_string(),
            backend,
            unlock: None,
        }
    }

    /// Have a lookup ask the user to unlock a locked keyring, unless `once`
    /// has asked already. For a connect the user started.
    pub fn unlocking(mut self, once: UnlockOnce) -> Self {
        self.unlock = Some(once);
        self
    }

    /// Why the keyring cannot answer, for the prompt's wording. Waits for
    /// the keyring, so not for the UI thread.
    pub fn trouble(&self) -> Option<KeyringTrouble> {
        match self.backend.is_locked() {
            Ok(locked) => locked.then_some(KeyringTrouble::Locked),
            Err(_) => Some(KeyringTrouble::Unreachable),
        }
    }

    /// Whether a lookup should search. A connect's asks the user to unlock a
    /// locked keyring first, and does not search one that stays locked.
    fn may_search(&self) -> bool {
        let Some(once) = &self.unlock else {
            return true;
        };
        // An unreachable one is left to the search, which logs why.
        if !matches!(self.backend.is_locked(), Ok(true)) {
            return true;
        }
        if !once.first() {
            return false;
        }
        match self.backend.unlock() {
            Ok(()) => true,
            Err(reason) => {
                tracing::warn!(
                    provider = "keyring",
                    session = %self.session_id,
                    error = %reason,
                    "the keyring stays locked; the next source answers"
                );
                false
            }
        }
    }

    /// Whether the keyring can be opened: tells "nothing stored" (a miss
    /// while available) from "backend unreachable".
    pub fn available(&self) -> bool {
        self.backend.probe().is_ok()
    }

    /// Whether a lookup would find a secret, told without reading it.
    pub fn contains(&self, session_id: &str, secret_type: &str) -> Result<bool, CredentialError> {
        if session_id == LIVE_CONNECT_SESSION_ID {
            return Ok(false);
        }
        let name = self.name_fallback(session_id).map(KeyedBy::Name);
        for key in std::iter::once(KeyedBy::Id(session_id)).chain(name) {
            let found = self
                .backend
                .exists(&search_attributes(key, secret_type), session_id)
                .map_err(CredentialError::Unavailable)?;
            if found {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Delete the session's `secret_type` entries: those keyed on the id,
    /// else those keyed on the session name.
    pub fn delete_entry(&self, session_id: &str, secret_type: &str) -> Result<(), CredentialError> {
        if session_id == LIVE_CONNECT_SESSION_ID {
            return Ok(());
        }
        let _writes = lock_writes();
        let served = |item: &Attributes| serves(item, session_id);
        let by_id = search_attributes(KeyedBy::Id(session_id), secret_type);
        let deleted = self
            .backend
            .delete(&by_id, &served)
            .map_err(CredentialError::StoreError)?;
        if let (0, Some(name)) = (deleted, self.name_fallback(session_id)) {
            let by_name = search_attributes(KeyedBy::Name(name), secret_type);
            self.backend
                .delete(&by_name, &served)
                .map_err(CredentialError::StoreError)?;
        }
        Ok(())
    }

    /// The secret stored under the session's own id. An item that only
    /// shares its name is none, and a keyring that cannot be read an error.
    pub fn own_secret(
        &self,
        secret_type: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, CredentialError> {
        let by_id = search_attributes(KeyedBy::Id(&self.session_id), secret_type);
        self.backend
            .find(&by_id, &self.session_id)
            .map_err(CredentialError::Unavailable)
    }

    /// Take back a [`store`](CredentialSource::store) of `stored`: the
    /// session's own entry holds `previous` again, or is gone when there was
    /// none. One that no longer holds `stored` is left alone.
    pub fn undo_store(
        &self,
        secret_type: &str,
        stored: &Zeroizing<Vec<u8>>,
        previous: Option<&Zeroizing<Vec<u8>>>,
    ) -> Result<(), CredentialError> {
        let _writes = lock_writes();
        let by_id = search_attributes(KeyedBy::Id(&self.session_id), secret_type);
        let undone = match previous {
            Some(previous) => self.backend.overwrite(&by_id, stored, previous).map(|_| ()),
            None => self
                .backend
                .find(&by_id, &self.session_id)
                .and_then(|current| match current {
                    Some(current) if current == *stored => {
                        self.backend.delete(&by_id, &|_| true).map(|_| ())
                    }
                    _ => Ok(()),
                }),
        };
        undone.map_err(CredentialError::StoreError)
    }

    fn create(
        &self,
        session_id: &str,
        session_name: &str,
        secret_type: &str,
        secret: &[u8],
    ) -> Result<(), CredentialError> {
        self.backend
            .create(
                &item_label(session_name, secret_type),
                &store_attributes(session_id, session_name, secret_type),
                secret,
            )
            .map_err(CredentialError::StoreError)
    }

    /// The name only stands in for this source's own session.
    fn name_fallback(&self, session_id: &str) -> Option<&str> {
        (session_id == self.session_id && !self.session_name.is_empty())
            .then_some(self.session_name.as_str())
    }
}

impl Default for KeyringSource {
    fn default() -> Self {
        Self::new(LIVE_CONNECT_SESSION_ID, "")
    }
}

impl fmt::Debug for KeyringSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyringSource")
            .field("session_id", &self.session_id)
            .field("session_name", &self.session_name)
            .finish_non_exhaustive()
    }
}

impl CredentialSource for KeyringSource {
    fn lookup(&self, session_id: &str, secret_type: &str) -> Option<Zeroizing<Vec<u8>>> {
        if session_id == LIVE_CONNECT_SESSION_ID || !self.may_search() {
            return None;
        }
        let name = self.name_fallback(session_id).map(KeyedBy::Name);
        for key in std::iter::once(KeyedBy::Id(session_id)).chain(name) {
            match self
                .backend
                .find(&search_attributes(key, secret_type), session_id)
            {
                Ok(Some(secret)) => return Some(secret),
                Ok(None) => {}
                Err(reason) => {
                    tracing::warn!(
                        provider = "keyring",
                        session = %session_id,
                        error = %reason,
                        "credential lookup failed; the next source answers"
                    );
                    return None;
                }
            }
        }
        None
    }

    fn store(
        &self,
        session_id: &str,
        session_name: &str,
        secret_type: &str,
        secret: &Zeroizing<Vec<u8>>,
    ) -> Result<(), CredentialError> {
        if session_id == LIVE_CONNECT_SESSION_ID {
            return Err(CredentialError::Unavailable(
                "keyring: no saved session to store under".into(),
            ));
        }
        let _writes = lock_writes();
        self.create(session_id, session_name, secret_type, secret)?;
        // The backend replaces an item only when every attribute matches,
        // so one stored under an earlier session name would stay and could
        // answer the next lookup.
        self.backend
            .delete(
                &search_attributes(KeyedBy::Id(session_id), secret_type),
                &|item| item.get("session_name").map(String::as_str) != Some(session_name),
            )
            .map_err(CredentialError::StaleEntry)?;
        Ok(())
    }

    /// Overwrites in place, so that an entry changed or deleted since the
    /// lookup is left alone. When the lookup hit an item by name, that item
    /// is another tool's and stays; the new entry wins over it, being keyed
    /// on the id.
    fn replace(
        &self,
        session_id: &str,
        secret_type: &str,
        old: &Zeroizing<Vec<u8>>,
        new: &Zeroizing<Vec<u8>>,
    ) -> Result<bool, CredentialError> {
        let _writes = lock_writes();
        let by_id = search_attributes(KeyedBy::Id(session_id), secret_type);
        let replaced = self
            .backend
            .overwrite(&by_id, old, new)
            .map_err(CredentialError::StoreError)?;
        if let Some(replaced) = replaced {
            return Ok(replaced);
        }
        let Some(name) = self.name_fallback(session_id) else {
            return Ok(false);
        };
        let by_name = search_attributes(KeyedBy::Name(name), secret_type);
        let found = self
            .backend
            .find(&by_name, session_id)
            .map_err(CredentialError::StoreError)?;
        if found.as_ref() != Some(old) {
            return Ok(false);
        }
        self.create(session_id, name, secret_type, new)?;
        Ok(true)
    }

    fn source_name(&self) -> &str {
        "keyring"
    }
}
