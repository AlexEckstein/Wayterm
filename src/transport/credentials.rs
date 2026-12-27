//! Credential sources and the chain over them (doc 05): keyring →
//! Bitwarden (when enabled) → prompt, first hit wins. Secrets are
//! `Zeroizing<Vec<u8>>` and are never logged, `Debug`-printed, or written
//! to SQLite.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::value::RawValue;
use zeroize::Zeroizing;

use crate::transport::auth::Identities;

mod chain;
pub use chain::{
    KEYRING_UNAVAILABLE_HINT, credential_sources, prompt_instructions, prompt_label, prompt_source,
    saved_sources,
};
mod saved;
pub use saved::{SavedCredential, SavedCredentials};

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

/// libsecret schema and application id (doc 05);
/// changing either orphans stored credentials.
const SCHEMA: &str = "com.alex-eckstein.wayterm.Session";
const APPLICATION: &str = "com.alex-eckstein.wayterm";

type Attributes = HashMap<String, String>;

/// The identity attribute a keyring search keys on.
enum KeyedBy<'a> {
    Id(&'a str),
    Name(&'a str),
}

/// Exact attribute equality, as Secret Service search is — never a
/// substring match.
fn search_attributes(key: KeyedBy<'_>, secret_type: &str) -> Attributes {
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
fn store_attributes(session_id: &str, session_name: &str, secret_type: &str) -> Attributes {
    let mut attributes = search_attributes(KeyedBy::Id(session_id), secret_type);
    attributes.insert("session_name".to_string(), session_name.to_string());
    attributes
}

/// Whether an item may answer for session `session_id`. One stored under
/// another session's id never does: it carries its session's name too, and
/// two sessions may share a name without sharing a host.
fn serves(item: &Attributes, session_id: &str) -> bool {
    item.get("session_id")
        .is_none_or(|owner| owner == session_id)
}

fn item_label(session_name: &str, secret_type: &str) -> String {
    format!("Wayterm — {session_name} ({secret_type})")
}

/// The keyring operations [`KeyringSource`] needs: oo7 in the app, an
/// in-memory fake in tests. An `Err` carries the backend's reason, never a
/// secret.
trait KeyringBackend: Send + Sync {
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
struct Oo7Backend;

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

fn lock_writes() -> MutexGuard<'static, ()> {
    KEYRING_WRITES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The OS keyring (libsecret schema `com.alex-eckstein.wayterm.Session`,
/// doc 05) for one saved session. Lookups key on the session id, then fall
/// back to the session name (items made by other tools), never to an item
/// stored under another session's id; an unreachable keyring is a miss, so
/// the prompt source answers.
pub struct KeyringSource {
    session_id: String,
    session_name: String,
    backend: Arc<dyn KeyringBackend>,
}

impl KeyringSource {
    pub fn new(session_id: &str, session_name: &str) -> Self {
        Self::with_backend(session_id, session_name, Arc::new(Oo7Backend))
    }

    fn with_backend(
        session_id: &str,
        session_name: &str,
        backend: Arc<dyn KeyringBackend>,
    ) -> Self {
        Self {
            session_id: session_id.to_string(),
            session_name: session_name.to_string(),
            backend,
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
        if session_id == LIVE_CONNECT_SESSION_ID {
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

/// How long one `bw` invocation may run before it is killed.
pub const BITWARDEN_TIMEOUT: Duration = Duration::from_secs(10);

/// The most output one `bw` invocation may print; more is a failure.
const BITWARDEN_MAX_OUTPUT: usize = 16 * 1024 * 1024;

/// The Bitwarden item a session resolves: `wayterm/<session_name>`.
pub fn bitwarden_item_name(session_name: &str) -> String {
    format!("wayterm/{session_name}")
}

/// Read-only source backed by the Bitwarden CLI (doc 05
/// §Bitwarden): one `bw list items` per lookup, nothing cached. The vault
/// session key comes from `BW_SESSION` at construction and reaches the
/// child through its environment only — argv is world-readable in
/// `/proc/<pid>/cmdline`.
pub struct BitwardenSource {
    bin: String,
    item: String,
    session_key: Option<Zeroizing<String>>,
    timeout: Duration,
}

impl BitwardenSource {
    /// A source for `session_name`, running `bin`, with the user's
    /// `BW_SESSION` (if any).
    pub fn new(bin: &str, session_name: &str) -> Self {
        let session_key = std::env::var("BW_SESSION").ok().map(Zeroizing::new);
        Self::with_session_key(bin, session_name, session_key)
    }

    /// As [`Self::new`], with the session key given rather than read from
    /// the environment.
    pub fn with_session_key(
        bin: &str,
        session_name: &str,
        session_key: Option<Zeroizing<String>>,
    ) -> Self {
        Self {
            bin: bin.to_string(),
            item: bitwarden_item_name(session_name),
            session_key,
            timeout: BITWARDEN_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl CredentialSource for BitwardenSource {
    /// The item's password answers whatever secret the session's method
    /// asks for (a session has one method, so one secret).
    fn lookup(&self, session_id: &str, _secret_type: &str) -> Option<Zeroizing<Vec<u8>>> {
        let mut cmd = Command::new(&self.bin);
        // Any `bw` search, `bw get` included, matches substrings, so the
        // exact name is picked out of the results here.
        cmd.args(["list", "items", "--search", &self.item, "--nointeraction"]);
        match &self.session_key {
            Some(key) => cmd.env("BW_SESSION", key.as_str()),
            None => cmd.env_remove("BW_SESSION"),
        };
        let found = run_with_timeout(cmd, self.timeout).and_then(|(status, stdout)| {
            if !status.success() {
                return Err(format!("bw failed: {status}"));
            }
            item_password(&stdout, &self.item).map_err(str::to_string)
        });
        match found {
            Ok(secret) => Some(secret),
            Err(err) => {
                // The item name is the session's name: never logged.
                tracing::warn!(
                    provider = "bitwarden",
                    session = %session_id,
                    error = %err,
                    "credential lookup failed"
                );
                None
            }
        }
    }

    // Read-only: the trait's default `store` answers `Unavailable`.
    fn source_name(&self) -> &str {
        "bitwarden"
    }
}

/// The two fields read from a vault item. Raw, because `serde_json` decodes
/// an escaped string through a buffer it does not wipe.
#[derive(Deserialize)]
struct VaultItem<'a> {
    #[serde(borrow)]
    name: Option<&'a RawValue>,
    #[serde(borrow)]
    login: Option<VaultLogin<'a>>,
}

#[derive(Deserialize)]
struct VaultLogin<'a> {
    #[serde(borrow)]
    password: Option<&'a RawValue>,
}

/// The password of the only item in `bw list items` output named exactly
/// `item`. The error never quotes the output; a `serde_json` one could.
fn item_password(json: &[u8], item: &str) -> Result<Zeroizing<Vec<u8>>, &'static str> {
    let items: Vec<VaultItem> = serde_json::from_slice(json).map_err(|_| "unreadable bw output")?;
    let mut named = items.iter().filter(|candidate| {
        candidate
            .name
            .and_then(decode_json_string)
            .is_some_and(|name| *name == item.as_bytes())
    });
    let found = named.next().ok_or("no item has the session's exact name")?;
    if named.next().is_some() {
        return Err("several items have the session's exact name");
    }
    found
        .login
        .as_ref()
        .and_then(|login| login.password)
        .and_then(decode_json_string)
        .filter(|password| !password.is_empty())
        .ok_or("the item has no password")
}

/// Decode a JSON string without leaving a copy behind; `None` for any other
/// value and for unpaired surrogates.
fn decode_json_string(raw: &RawValue) -> Option<Zeroizing<Vec<u8>>> {
    let mut rest = raw.get().strip_prefix('"')?.strip_suffix('"')?;
    // Decoding never lengthens a string, so this never regrows.
    let mut out = Zeroizing::new(Vec::with_capacity(rest.len()));
    while let Some(at) = rest.find('\\') {
        out.extend_from_slice(&rest.as_bytes()[..at]);
        let escape = *rest.as_bytes().get(at + 1)?;
        rest = &rest[at + 2..];
        let decoded = match escape {
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let mut unit = u32::from(take_hex4(&mut rest)?);
                if (0xD800..0xDC00).contains(&unit) {
                    rest = rest.strip_prefix("\\u")?;
                    let low = u32::from(take_hex4(&mut rest)?);
                    if !(0xDC00..0xE000).contains(&low) {
                        return None;
                    }
                    unit = 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                }
                char::from_u32(unit)?
            }
            other => char::from(other),
        };
        out.extend_from_slice(decoded.encode_utf8(&mut [0; 4]).as_bytes());
    }
    out.extend_from_slice(rest.as_bytes());
    Some(out)
}

fn take_hex4(rest: &mut &str) -> Option<u16> {
    let (digits, tail) = rest.split_at_checked(4)?;
    *rest = tail;
    u16::from_str_radix(digits, 16).ok()
}

/// What `bw status` says, reduced to what the Settings page shows. The
/// probe runs without `BW_SESSION`, so it never holds a secret, and only
/// the `status` field of its output is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BitwardenStatus {
    /// The CLI ran; `state` is its `status` field (`unauthenticated`,
    /// `locked`, `unlocked`) when it printed one.
    Detected { state: Option<String> },
    /// The CLI is missing, failed, or timed out; the reason is one line.
    NotDetected(String),
}

/// Run `<bin> status --nointeraction` and classify the result.
pub fn bitwarden_status(bin: &str) -> BitwardenStatus {
    let mut cmd = Command::new(bin);
    cmd.args(["status", "--nointeraction"])
        .env_remove("BW_SESSION");
    match run_with_timeout(cmd, BITWARDEN_TIMEOUT) {
        Ok((status, stdout)) => classify_bitwarden_status(status.success(), &stdout),
        Err(err) => BitwardenStatus::NotDetected(err),
    }
}

/// Classify a finished `bw status` run.
pub fn classify_bitwarden_status(success: bool, stdout: &[u8]) -> BitwardenStatus {
    if !success {
        return BitwardenStatus::NotDetected("bw status failed".into());
    }
    let state = serde_json::from_slice::<serde_json::Value>(stdout)
        .ok()
        .and_then(|json| json.get("status")?.as_str().map(str::to_string));
    BitwardenStatus::Detected { state }
}

/// Spawn `cmd` with stdout captured and wait up to `timeout`; a child still
/// running then is killed. `Err` is a one-line reason with no output in it.
fn run_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> Result<(ExitStatus, Zeroizing<Vec<u8>>), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|err| format!("cannot run bw: {err}"))?;
    let result = wait_for_output(&mut child, timeout);
    if result.is_err() {
        kill(&mut child);
    }
    result
}

/// Reads while the child runs, or output beyond the pipe's capacity would
/// block it. The read has its own thread, which a process that inherited the
/// pipe and outlives the child cannot make this wait for.
fn wait_for_output(
    child: &mut Child,
    timeout: Duration,
) -> Result<(ExitStatus, Zeroizing<Vec<u8>>), String> {
    let deadline = Instant::now() + timeout;
    let timed_out = || format!("bw timed out after {}s", timeout.as_secs_f32());
    let pipe = child.stdout.take().ok_or("bw has no output pipe")?;
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("bw-output".into())
        .spawn(move || sender.send(read_wiping(pipe, BITWARDEN_MAX_OUTPUT)))
        .map_err(|err| format!("reading bw output failed: {err}"))?;
    let stdout = receiver.recv_timeout(timeout).map_err(|err| match err {
        RecvTimeoutError::Timeout => timed_out(),
        RecvTimeoutError::Disconnected => "reading bw output failed".to_string(),
    })??;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok((status, stdout)),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => return Err(timed_out()),
            Err(err) => return Err(format!("waiting for bw failed: {err}")),
        }
    }
}

/// Read to the end, failing once `limit` bytes arrived. The buffer grows by
/// hand: a `Vec` frees its old allocation without wiping it.
fn read_wiping(mut from: impl Read, limit: usize) -> Result<Zeroizing<Vec<u8>>, String> {
    let mut buffer = Zeroizing::new(vec![0; limit.min(16 * 1024)]);
    let mut len = 0;
    loop {
        if len == buffer.len() {
            if len >= limit {
                return Err("bw printed too much output".into());
            }
            let mut larger = Zeroizing::new(vec![0; (len * 2).min(limit)]);
            larger[..len].copy_from_slice(&buffer);
            buffer = larger;
        }
        match from.read(&mut buffer[len..]) {
            Ok(0) => {
                buffer.truncate(len);
                return Ok(buffer);
            }
            Ok(read) => len += read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(format!("reading bw output failed: {err}")),
        }
    }
}

fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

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
