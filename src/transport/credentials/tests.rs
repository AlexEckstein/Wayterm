use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use super::keyring::{
    Attributes, KeyedBy, KeyringBackend, item_label, search_attributes, serves, store_attributes,
};
use super::*;

pub(crate) struct MockSource {
    name: &'static str,
    secret: Option<&'static [u8]>,
    storable: bool,
}

impl MockSource {
    pub(crate) fn boxed(
        name: &'static str,
        secret: Option<&'static [u8]>,
    ) -> Box<dyn CredentialSource> {
        Box::new(Self {
            name,
            secret,
            storable: false,
        })
    }
}

impl CredentialSource for MockSource {
    fn lookup(&self, _: &str, _: &str) -> Option<Zeroizing<Vec<u8>>> {
        self.secret.map(|s| Zeroizing::new(s.to_vec()))
    }

    fn store(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &Zeroizing<Vec<u8>>,
    ) -> Result<(), CredentialError> {
        if self.storable {
            Ok(())
        } else {
            Err(CredentialError::Unavailable(self.name.into()))
        }
    }

    fn source_name(&self) -> &str {
        self.name
    }
}

#[test]
fn lookup_returns_the_first_hit_in_priority_order() {
    let mgr = CredentialManager::new(vec![
        MockSource::boxed("empty", None),
        MockSource::boxed("keyring", Some(b"keyring-pw")),
        MockSource::boxed("bitwarden", Some(b"vault-pw")),
        Box::new(PromptSource::new(Arc::new(|_, _| Some(secret(b"typed"))))),
    ]);
    assert_eq!(
        &*mgr.lookup_saved("password").unwrap().secret,
        b"keyring-pw"
    );
    assert_eq!(&*mgr.ask("password").unwrap(), b"typed");

    let empty = CredentialManager::new(vec![MockSource::boxed("a", None)]);
    assert!(empty.lookup_saved("password").is_none());
    assert!(empty.ask("password").is_none());
}

#[test]
fn store_uses_the_first_source_that_can() {
    let secret = Zeroizing::new(b"x".to_vec());
    let storable = Box::new(MockSource {
        name: "storable",
        secret: None,
        storable: true,
    });
    let mgr = CredentialManager::new(vec![MockSource::boxed("prompt", None), storable]);
    assert!(mgr.store("s", "S", "password", &secret).is_ok());

    // The keyring refuses the id-less placeholder before reaching any
    // backend, so this holds with or without a live Secret Service.
    let none = CredentialManager::new(vec![
        Box::new(KeyringSource::default()) as Box<dyn CredentialSource>,
        Box::new(PromptSource::new(Arc::new(|_, _| None))),
    ]);
    assert!(matches!(
        none.store(LIVE_CONNECT_SESSION_ID, "S", "password", &secret),
        Err(CredentialError::Unavailable(_))
    ));
}

#[test]
fn debug_names_sources_but_never_secrets() {
    let mgr = CredentialManager::new(vec![MockSource::boxed("keyring", Some(b"supersecret"))]);
    let debug = format!("{mgr:?}");
    assert!(debug.contains("keyring"));
    assert!(!debug.contains("supersecret"));
}

// ---------------------------------------------------------------------------
// KeyringSource, against an in-memory keyring (no Secret Service needed)
// ---------------------------------------------------------------------------

/// Secret Service semantics: a search matches items carrying every
/// queried attribute with an equal value; creating with `replace` swaps out
/// an item with identical attributes.
#[derive(Default)]
pub(crate) struct FakeKeyring {
    items: Mutex<Vec<(String, Attributes, Vec<u8>)>>,
    /// Every call fails with this reason (backend unreachable).
    broken: Option<&'static str>,
    /// Writes fail with this reason (a locked collection).
    read_only: Option<&'static str>,
    /// Unlocking fails with this reason (the user refused).
    locked: Option<&'static str>,
    /// Deletes fail with this reason.
    undeletable: Option<&'static str>,
    /// Creates succeed and store nothing.
    forgetful: bool,
    /// Writes fail with this reason, for as long as it is set.
    writes_refused: Mutex<Option<&'static str>>,
    /// Runs once, after the next `find` has its answer.
    after_find: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The collection is locked: a search of it finds nothing.
    collection_locked: AtomicBool,
    /// How often the user was asked to unlock.
    unlock_requests: AtomicUsize,
    /// How many calls reached the keyring.
    calls: AtomicUsize,
}

impl FakeKeyring {
    pub(crate) fn broken(reason: &'static str) -> Arc<Self> {
        Arc::new(Self {
            broken: Some(reason),
            ..Self::default()
        })
    }

    pub(crate) fn read_only(reason: &'static str) -> Self {
        Self {
            read_only: Some(reason),
            ..Self::default()
        }
    }

    pub(crate) fn forgetful() -> Self {
        Self {
            forgetful: true,
            ..Self::default()
        }
    }

    /// A locked keyring whose unlock prompt fails with `reason`.
    pub(crate) fn stays_locked(reason: &'static str) -> Arc<Self> {
        Arc::new(Self {
            locked: Some(reason),
            collection_locked: AtomicBool::new(true),
            ..Self::default()
        })
    }

    pub(crate) fn lock_collection(&self) {
        self.collection_locked.store(true, Ordering::SeqCst);
    }

    pub(crate) fn unlock_requests(&self) -> usize {
        self.unlock_requests.load(Ordering::SeqCst)
    }

    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn shut(&self) -> bool {
        self.collection_locked.load(Ordering::SeqCst)
    }

    pub(crate) fn after_next_find(&self, run: impl FnOnce() + Send + 'static) {
        *self.after_find.lock().unwrap() = Some(Box::new(run));
    }

    pub(crate) fn refuse_writes(&self, reason: Option<&'static str>) {
        *self.writes_refused.lock().unwrap() = reason;
    }

    /// An item as the real schema (or another libsecret client) writes it.
    pub(crate) fn seed(&self, attributes: &[(&str, &str)], secret: &[u8]) {
        let attributes = attributes
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let item = ("seeded".to_string(), attributes, secret.to_vec());
        self.items.lock().unwrap().push(item);
    }

    pub(crate) fn len(&self) -> usize {
        self.items.lock().unwrap().len()
    }

    fn check(&self) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.broken.map_or(Ok(()), |reason| Err(reason.to_string()))
    }

    fn check_write(&self) -> Result<(), String> {
        self.check()?;
        self.read_only
            .or(*self.writes_refused.lock().unwrap())
            .map_or(Ok(()), |reason| Err(reason.to_string()))
    }
}

fn matches(item: &Attributes, query: &Attributes) -> bool {
    query.iter().all(|(k, v)| item.get(k) == Some(v))
}

impl KeyringBackend for FakeKeyring {
    fn probe(&self) -> Result<(), String> {
        self.check()
    }

    fn find(
        &self,
        attributes: &Attributes,
        session_id: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
        self.check()?;
        let found = self
            .items
            .lock()
            .unwrap()
            .iter()
            .filter(|_| !self.shut())
            .find(|(_, item, _)| matches(item, attributes) && serves(item, session_id))
            .map(|(_, _, secret)| Zeroizing::new(secret.clone()));
        let hook = self.after_find.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        Ok(found)
    }

    fn exists(&self, attributes: &Attributes, session_id: &str) -> Result<bool, String> {
        self.check()?;
        let items = self.items.lock().unwrap();
        Ok(!self.shut()
            && items
                .iter()
                .any(|(_, item, _)| matches(item, attributes) && serves(item, session_id)))
    }

    fn list(&self, attributes: &Attributes) -> Result<Vec<Attributes>, String> {
        self.check()?;
        let items = self.items.lock().unwrap();
        Ok(items
            .iter()
            .filter(|(_, item, _)| !self.shut() && matches(item, attributes))
            .map(|(_, item, _)| item.clone())
            .collect())
    }

    fn is_locked(&self) -> Result<bool, String> {
        self.check()?;
        Ok(self.shut())
    }

    fn unlock(&self) -> Result<(), String> {
        self.check()?;
        self.unlock_requests.fetch_add(1, Ordering::SeqCst);
        if let Some(reason) = self.locked {
            return Err(reason.to_string());
        }
        self.collection_locked.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn set_secret(&self, attributes: &Attributes, secret: &[u8]) -> Result<usize, String> {
        self.check_write()?;
        let mut changed = 0;
        for (_, item, stored) in self.items.lock().unwrap().iter_mut() {
            if item == attributes {
                *stored = secret.to_vec();
                changed += 1;
            }
        }
        Ok(changed)
    }

    fn create(&self, label: &str, attributes: &Attributes, secret: &[u8]) -> Result<(), String> {
        self.check_write()?;
        if self.forgetful {
            return Ok(());
        }
        let mut items = self.items.lock().unwrap();
        items.retain(|(_, item, _)| item != attributes);
        items.push((label.to_string(), attributes.clone(), secret.to_vec()));
        Ok(())
    }

    fn overwrite(
        &self,
        attributes: &Attributes,
        old: &[u8],
        new: &[u8],
    ) -> Result<Option<bool>, String> {
        self.check_write()?;
        let mut replaced = None;
        for (_, item, stored) in self.items.lock().unwrap().iter_mut() {
            if matches(item, attributes) {
                let current = stored == old;
                if current {
                    *stored = new.to_vec();
                }
                replaced = Some(current || replaced == Some(true));
            }
        }
        Ok(replaced)
    }

    fn delete(
        &self,
        attributes: &Attributes,
        doomed: &dyn Fn(&Attributes) -> bool,
    ) -> Result<usize, String> {
        self.check_write()?;
        // A search of a locked collection finds nothing to delete.
        if self.shut() {
            return Ok(0);
        }
        if let Some(reason) = self.undeletable {
            return Err(reason.to_string());
        }
        let mut items = self.items.lock().unwrap();
        let before = items.len();
        items.retain(|(_, item, _)| !(matches(item, attributes) && doomed(item)));
        Ok(before - items.len())
    }
}

const SCHEMA_ATTR: (&str, &str) = ("xdg:schema", "com.alex-eckstein.wayterm.Session");
const APP_ATTR: (&str, &str) = ("application", "com.alex-eckstein.wayterm");

/// An item another tool made for session "prod-db": no session id.
pub(crate) const NAME_ONLY_PASSWORD: [(&str, &str); 4] = [
    SCHEMA_ATTR,
    APP_ATTR,
    ("session_name", "prod-db"),
    ("secret_type", "password"),
];

pub(crate) fn keyring(fake: &Arc<FakeKeyring>) -> KeyringSource {
    keyring_for(fake, "42", "prod-db")
}

/// The fake as session `id`, `name` reaches it.
pub(crate) fn keyring_for(fake: &Arc<FakeKeyring>, id: &str, name: &str) -> KeyringSource {
    KeyringSource::with_backend(id, name, Arc::clone(fake) as Arc<dyn KeyringBackend>)
}

pub(crate) fn saved(fake: &Arc<FakeKeyring>) -> SavedCredentials {
    SavedCredentials::with_backend(Arc::clone(fake) as Arc<dyn KeyringBackend>)
}

pub(crate) fn secret(bytes: &[u8]) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(bytes.to_vec())
}

#[test]
fn attribute_maps_follow_the_schema() {
    let owned = |pairs: &[(&str, &str)]| -> Attributes {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    assert_eq!(
        store_attributes("42", "prod-db", "password"),
        owned(&[
            SCHEMA_ATTR,
            APP_ATTR,
            ("session_id", "42"),
            ("session_name", "prod-db"),
            ("secret_type", "password"),
        ])
    );
    assert_eq!(
        search_attributes(KeyedBy::Id("42"), "key_passphrase"),
        owned(&[
            SCHEMA_ATTR,
            APP_ATTR,
            ("session_id", "42"),
            ("secret_type", "key_passphrase"),
        ])
    );
    assert_eq!(
        search_attributes(KeyedBy::Name("prod-db"), "vnc_password"),
        owned(&[
            SCHEMA_ATTR,
            APP_ATTR,
            ("session_name", "prod-db"),
            ("secret_type", "vnc_password"),
        ])
    );
    assert_eq!(
        item_label("prod-db", "password"),
        "Wayterm — prod-db (password)"
    );
}

#[test]
fn lookup_finds_the_entry_stored_for_this_session_id() {
    let fake = Arc::new(FakeKeyring::default());
    fake.seed(
        &[
            SCHEMA_ATTR,
            APP_ATTR,
            ("session_id", "42"),
            ("session_name", "other-name"),
            ("secret_type", "password"),
        ],
        b"test-secret",
    );
    let source = keyring(&fake);
    assert_eq!(&*source.lookup("42", "password").unwrap(), b"test-secret");
    assert!(source.lookup("42", "key_passphrase").is_none());
    assert!(source.lookup("43", "password").is_none(), "other session");
}

#[test]
fn lookup_falls_back_to_the_exact_session_name() {
    let fake = Arc::new(FakeKeyring::default());
    fake.seed(
        &[
            SCHEMA_ATTR,
            APP_ATTR,
            ("session_name", "prod-db"),
            ("secret_type", "password"),
        ],
        b"by-name",
    );
    fake.seed(
        &[
            SCHEMA_ATTR,
            APP_ATTR,
            ("session_name", "prod"),
            ("secret_type", "key_passphrase"),
        ],
        b"substring",
    );
    let source = keyring(&fake);
    assert_eq!(&*source.lookup("42", "password").unwrap(), b"by-name");
    // "prod" is a prefix of "prod-db": equality only, never a substring.
    assert!(source.lookup("42", "key_passphrase").is_none());
    // The name belongs to session 42; another id does not inherit it.
    assert!(source.lookup("43", "password").is_none());
}

/// Sessions may share a name: an imported "prod-db" pointing somewhere
/// else must not be handed, or delete, the password saved for this one.
#[test]
fn the_name_fallback_never_touches_another_sessions_entry() {
    let fake = Arc::new(FakeKeyring::default());
    keyring(&fake)
        .store("42", "prod-db", "password", &secret(b"mine"))
        .unwrap();
    let namesake = KeyringSource::with_backend(
        "77",
        "prod-db",
        Arc::clone(&fake) as Arc<dyn KeyringBackend>,
    );

    assert!(namesake.lookup("77", "password").is_none());
    namesake.delete_entry("77", "password").unwrap();
    assert_eq!(fake.len(), 1, "the namesake deleted session 42's entry");
    assert_eq!(&*keyring(&fake).lookup("42", "password").unwrap(), b"mine");

    // An item no session id owns still answers by name.
    let name_only = [
        SCHEMA_ATTR,
        APP_ATTR,
        ("session_name", "prod-db"),
        ("secret_type", "password"),
    ];
    fake.seed(&name_only, b"by-name");
    assert_eq!(&*namesake.lookup("77", "password").unwrap(), b"by-name");
}

#[test]
fn the_session_id_entry_wins_over_the_name_entry() {
    let fake = Arc::new(FakeKeyring::default());
    let name_only = [
        SCHEMA_ATTR,
        APP_ATTR,
        ("session_name", "prod-db"),
        ("secret_type", "password"),
    ];
    fake.seed(&name_only, b"by-name");
    keyring(&fake)
        .store("42", "renamed", "password", &secret(b"by-id"))
        .unwrap();
    assert_eq!(&*keyring(&fake).lookup("42", "password").unwrap(), b"by-id");
}

#[test]
fn an_unreachable_keyring_is_a_miss_not_a_secret() {
    let fake = FakeKeyring::broken("no Secret Service on the bus");
    let source = keyring(&fake);
    assert!(source.lookup("42", "password").is_none());

    // A saved session's manager: under the placeholder the keyring would
    // not be asked at all.
    let mgr = CredentialManager::for_session(
        "42",
        vec![
            Box::new(keyring(&fake)),
            Box::new(PromptSource::new(Arc::new(|_, _| {
                Some(secret(b"prompted"))
            }))),
        ],
    );
    assert!(mgr.lookup_saved("password").is_none());
    assert_eq!(&*mgr.ask("password").unwrap(), b"prompted");
}

/// The captured line holding `message`, or a panic showing all of them.
pub(crate) fn logged_line<'a>(output: &'a str, message: &str) -> &'a str {
    output
        .lines()
        .find(|line| line.contains(message))
        .unwrap_or_else(|| panic!("no {message:?} line in:\n{output}"))
}

#[test]
fn an_unreachable_keyring_is_logged_with_its_reason() {
    let fake = FakeKeyring::broken("no Secret Service on the bus");
    let source = keyring(&fake);
    let (buffer, guard) = crate::logging::tests::capture(None);
    assert!(source.lookup("42", "password").is_none());
    drop(guard);

    let output = buffer.contents();
    let line = logged_line(&output, "credential lookup failed");
    assert!(line.contains("WARN"), "{line}");
    assert!(line.contains(r#"provider="keyring""#), "{line}");
    assert!(line.contains("session=42"), "{line}");
    assert!(line.contains("no Secret Service on the bus"), "{line}");
    assert!(!output.contains("prod-db"), "{output}");
}

#[test]
fn the_placeholder_session_id_never_reaches_the_keyring() {
    let fake = Arc::new(FakeKeyring::default());
    let source = KeyringSource::with_backend(
        LIVE_CONNECT_SESSION_ID,
        "quick",
        Arc::clone(&fake) as Arc<dyn KeyringBackend>,
    );
    let stored = source.store(LIVE_CONNECT_SESSION_ID, "quick", "password", &secret(b"x"));
    assert!(matches!(stored, Err(CredentialError::Unavailable(_))));
    assert_eq!(fake.len(), 0);

    fake.seed(
        &[
            SCHEMA_ATTR,
            APP_ATTR,
            ("session_id", LIVE_CONNECT_SESSION_ID),
            ("session_name", "quick"),
            ("secret_type", "password"),
        ],
        b"shared",
    );
    assert!(source.lookup(LIVE_CONNECT_SESSION_ID, "password").is_none());
    assert!(
        !source
            .contains(LIVE_CONNECT_SESSION_ID, "password")
            .unwrap()
    );
    assert!(
        source
            .delete_entry(LIVE_CONNECT_SESSION_ID, "password")
            .is_ok()
    );
    assert_eq!(fake.len(), 1, "placeholder entries are left alone");
}

#[test]
fn store_writes_one_labelled_item_and_replaces_it() {
    let fake = Arc::new(FakeKeyring::default());
    let source = keyring(&fake);
    source
        .store("42", "prod-db", "password", &secret(b"first"))
        .unwrap();
    source
        .store("42", "prod-db", "password", &secret(b"second"))
        .unwrap();

    let items = fake.items.lock().unwrap();
    assert_eq!(items.len(), 1, "replace = true");
    let (label, attributes, stored) = &items[0];
    assert_eq!(label, "Wayterm — prod-db (password)");
    assert_eq!(attributes, &store_attributes("42", "prod-db", "password"));
    assert_eq!(stored, b"second");
}

/// A renamed session's entry still carries the old name: replacing must
/// not leave the stale entry beside a new one.
#[test]
fn replace_overwrites_the_entry_of_a_renamed_session() {
    let fake = Arc::new(FakeKeyring::default());
    let source = keyring(&fake);
    source
        .store("42", "old-name", "password", &secret(b"stale"))
        .unwrap();
    source
        .store("43", "staging", "password", &secret(b"theirs"))
        .unwrap();
    let replaced = source.replace("42", "password", &secret(b"stale"), &secret(b"new"));
    assert!(replaced.unwrap());
    assert_eq!(fake.len(), 2);
    assert_eq!(&*source.lookup("42", "password").unwrap(), b"new");
    assert_eq!(&*source.lookup("43", "password").unwrap(), b"theirs");
}

#[test]
fn replace_leaves_an_item_found_by_name_and_outranks_it() {
    let fake = Arc::new(FakeKeyring::default());
    fake.seed(&NAME_ONLY_PASSWORD, b"theirs");
    let source = keyring(&fake);
    let replaced = source.replace("42", "password", &secret(b"theirs"), &secret(b"new"));
    assert!(replaced.unwrap());
    assert_eq!(&*source.lookup("42", "password").unwrap(), b"new");
    let items = fake.items.lock().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].2, b"theirs");
}

/// The session may be edited or deleted while a connect is running.
#[test]
fn replace_leaves_an_entry_changed_or_deleted_since_the_lookup() {
    let fake = Arc::new(FakeKeyring::default());
    let source = keyring(&fake);
    let replace = || {
        source
            .replace("42", "password", &secret(b"stale"), &secret(b"typed"))
            .unwrap()
    };
    assert!(!replace(), "deleted");
    assert_eq!(fake.len(), 0);

    fake.seed(&NAME_ONLY_PASSWORD, b"theirs, changed");
    assert!(!replace(), "another tool's item changed");
    assert_eq!(fake.len(), 1);

    source
        .store("42", "prod-db", "password", &secret(b"edited"))
        .unwrap();
    assert!(!replace(), "saved anew in the session dialog");
    assert_eq!(&*source.lookup("42", "password").unwrap(), b"edited");
}

/// The session dialog renames and saves while a connect, having checked the
/// entry it read, is about to write its correction.
#[test]
fn a_save_during_a_correction_wins_and_leaves_one_entry() {
    let fake = Arc::new(FakeKeyring::default());
    fake.seed(&NAME_ONLY_PASSWORD, b"theirs");
    let (done, saved) = std::sync::mpsc::channel();
    let dialog = keyring(&fake);
    *fake.after_find.lock().unwrap() = Some(Box::new(move || {
        std::thread::spawn(move || {
            dialog
                .store("42", "renamed", "password", &secret(b"edited"))
                .unwrap();
            done.send(()).unwrap();
        });
        // Long enough for an unguarded save to get in between.
        std::thread::sleep(Duration::from_millis(100));
    }));
    let source = keyring(&fake);
    let replaced = source.replace("42", "password", &secret(b"theirs"), &secret(b"typed"));
    assert!(replaced.unwrap());
    saved.recv().unwrap();
    assert_eq!(&*source.lookup("42", "password").unwrap(), b"edited");
    assert_eq!(fake.len(), 2, "the other tool's item and the saved one");
}

#[test]
fn a_store_that_cannot_clear_the_old_entry_says_the_secret_was_saved() {
    let fake = Arc::new(FakeKeyring {
        undeletable: Some("item is locked"),
        ..Default::default()
    });
    match keyring(&fake).store("42", "prod-db", "password", &secret(b"new")) {
        Err(CredentialError::StaleEntry(reason)) => assert!(reason.contains("locked")),
        other => panic!("expected StaleEntry, got {other:?}"),
    }
    assert_eq!(fake.len(), 1);
}

#[test]
fn a_saved_secret_is_looked_up_without_asking_and_replaced_where_it_was() {
    let fake = Arc::new(FakeKeyring::default());
    let prompt = || PromptSource::new(Arc::new(|_, _| Some(secret(b"typed"))));
    let mgr =
        CredentialManager::for_session("42", vec![Box::new(keyring(&fake)), Box::new(prompt())]);
    assert!(mgr.lookup_saved("password").is_none());
    assert_eq!(&*mgr.ask("password").unwrap(), b"typed");

    // Bitwarden's stays: it is read-only, and nothing moves to the keyring.
    let mgr = CredentialManager::for_session(
        "42",
        vec![
            Box::new(keyring(&fake)),
            MockSource::boxed("bitwarden", Some(b"vault")),
            Box::new(prompt()),
        ],
    );
    let saved = mgr.lookup_saved("password").unwrap();
    assert_eq!(&*saved.secret, b"vault");
    assert!(matches!(
        mgr.replace(&saved, "password", &secret(b"new")),
        Err(CredentialError::Unavailable(_))
    ));
    assert_eq!(fake.len(), 0);

    fake.seed(&NAME_ONLY_PASSWORD, b"stale");
    let saved = mgr.lookup_saved("password").unwrap();
    assert_eq!(&*saved.secret, b"stale");
    assert!(mgr.replace(&saved, "password", &secret(b"new")).unwrap());
    assert_eq!(&*mgr.lookup_saved("password").unwrap().secret, b"new");
}

#[test]
fn an_undone_store_leaves_the_keyring_as_it_was() {
    let fake = Arc::new(FakeKeyring::default());
    fake.seed(&NAME_ONLY_PASSWORD, b"another tool's");
    let source = keyring(&fake);
    let (old, new) = (secret(b"old"), secret(b"new"));
    let lookup = || source.lookup("42", "password").unwrap().to_vec();
    assert_eq!(source.own_secret("password").unwrap(), None);

    source.store("42", "prod-db", "password", &new).unwrap();
    source.undo_store("password", &new, None).unwrap();
    assert_eq!(fake.len(), 1, "the item found by name stays");
    assert_eq!(lookup(), b"another tool's");

    source.store("42", "prod-db", "password", &old).unwrap();
    let previous = source.own_secret("password").unwrap();
    assert_eq!(previous, Some(old.clone()));
    source.store("42", "prod-db", "password", &new).unwrap();
    source
        .undo_store("password", &new, previous.as_ref())
        .unwrap();
    assert_eq!(lookup(), b"old");

    // Changed by someone else since.
    for previous in [None, Some(&new)] {
        source.undo_store("password", &new, previous).unwrap();
        assert_eq!(lookup(), b"old");
    }
    let broken = keyring(&FakeKeyring::broken("down"));
    assert!(broken.own_secret("password").is_err());
    assert!(broken.undo_store("password", &new, None).is_err());
}

#[test]
fn store_failures_carry_the_backend_reason() {
    let source = keyring(&FakeKeyring::broken("collection is locked"));
    match source.store("42", "prod-db", "password", &secret(b"x")) {
        Err(CredentialError::StoreError(reason)) => assert!(reason.contains("locked")),
        other => panic!("expected StoreError, got {other:?}"),
    }
    // A real error stops the manager's walk instead of skipping ahead.
    let storable = Box::new(MockSource {
        name: "storable",
        secret: None,
        storable: true,
    });
    let mgr = CredentialManager::new(vec![Box::new(source), storable]);
    let stored = mgr.store("42", "prod-db", "password", &secret(b"x"));
    assert!(matches!(stored, Err(CredentialError::StoreError(_))));
}

#[test]
fn delete_entry_removes_by_id_then_by_name() {
    let fake = Arc::new(FakeKeyring::default());
    let source = keyring(&fake);
    source
        .store("42", "prod-db", "password", &secret(b"mine"))
        .unwrap();
    source
        .store("43", "staging", "password", &secret(b"theirs"))
        .unwrap();
    let name_only = [
        SCHEMA_ATTR,
        APP_ATTR,
        ("session_name", "prod-db"),
        ("secret_type", "password"),
    ];
    fake.seed(&name_only, b"by-name");

    source.delete_entry("42", "password").unwrap();
    assert_eq!(fake.len(), 2, "the id entry goes; the name entry waits");
    assert_eq!(&*source.lookup("42", "password").unwrap(), b"by-name");

    source.delete_entry("42", "password").unwrap();
    assert!(source.lookup("42", "password").is_none());
    assert_eq!(&*source.lookup("43", "password").unwrap(), b"theirs");

    // Nothing left to delete is not an error.
    assert!(source.delete_entry("42", "password").is_ok());
}

/// The backend's replace is by equal attributes, the session name included.
#[test]
fn storing_after_a_rename_replaces_the_old_entry() {
    let fake = Arc::new(FakeKeyring::default());
    let source = keyring(&fake);
    source
        .store("42", "prod-db", "password", &secret(b"old"))
        .unwrap();
    source
        .store("42", "prod-db", "key_passphrase", &secret(b"phrase"))
        .unwrap();
    source
        .store("43", "prod-db", "password", &secret(b"theirs"))
        .unwrap();

    source
        .store("42", "renamed", "password", &secret(b"new"))
        .unwrap();
    assert_eq!(&*source.lookup("42", "password").unwrap(), b"new");
    assert_eq!(&*source.lookup("42", "key_passphrase").unwrap(), b"phrase");
    assert_eq!(&*source.lookup("43", "password").unwrap(), b"theirs");
    assert_eq!(fake.len(), 3);
}

/// `contains` answers as a lookup would, over the same items.
#[test]
fn contains_follows_the_lookup_rules() {
    let fake = Arc::new(FakeKeyring::default());
    let source = keyring(&fake);
    let has = |source: &KeyringSource, id: &str, secret_type: &str| {
        let found = source.contains(id, secret_type).unwrap();
        assert_eq!(found, source.lookup(id, secret_type).is_some());
        found
    };
    assert!(!has(&source, "42", "password"));

    source
        .store("42", "prod-db", "password", &secret(b"mine"))
        .unwrap();
    assert!(has(&source, "42", "password"));
    assert!(!has(&source, "42", "key_passphrase"), "other secret type");
    assert!(!has(&source, "43", "password"), "other session");

    let namesake = KeyringSource::with_backend(
        "77",
        "prod-db",
        Arc::clone(&fake) as Arc<dyn KeyringBackend>,
    );
    assert!(
        !has(&namesake, "77", "password"),
        "session 42 owns the item"
    );
    let name_only = [
        SCHEMA_ATTR,
        APP_ATTR,
        ("session_name", "prod-db"),
        ("secret_type", "password"),
    ];
    fake.seed(&name_only, b"by-name");
    assert!(has(&namesake, "77", "password"));
}

#[test]
fn contains_reports_an_unreachable_keyring() {
    let source = keyring(&FakeKeyring::broken("no Secret Service on the bus"));
    assert!(matches!(
        source.contains("42", "password"),
        Err(CredentialError::Unavailable(_))
    ));
}

/// The entry stored under `id`, or by name only.
fn listed(fake: &Arc<FakeKeyring>, id: Option<&str>) -> SavedCredential {
    let mut entries = saved(fake).list().unwrap();
    entries.retain(|entry| entry.session_id() == id);
    assert_eq!(entries.len(), 1);
    entries.remove(0)
}

#[test]
fn the_list_holds_wayterms_items_and_never_a_secret() {
    let fake = Arc::new(FakeKeyring::default());
    assert_eq!(saved(&fake).list().unwrap(), []);
    keyring(&fake)
        .store("42", "prod-db", "key_passphrase", &secret(b"test-secret"))
        .unwrap();
    fake.seed(&NAME_ONLY_PASSWORD, b"test-secret");
    // Another application's item, and one only claiming to be ours.
    fake.seed(&[("application", "org.example.browser")], b"theirs");
    fake.seed(&[APP_ATTR, ("session_id", "42")], b"theirs");

    assert_eq!(saved(&fake).list().unwrap().len(), 2);
    let entry = listed(&fake, Some("42"));
    assert_eq!(entry.session_name(), Some("prod-db"));
    assert_eq!(entry.secret_type(), "key_passphrase");
    let entry = listed(&fake, None);
    assert_eq!(entry.session_name(), Some("prod-db"));
    assert_eq!(entry.secret_type(), "password");
    assert!(!format!("{:?}", saved(&fake).list()).contains("test-secret"));
}

/// The name-only item's attributes are a subset of the session's own, so a
/// match that is not exact would reach both.
#[test]
fn change_and_forget_reach_only_the_chosen_item() {
    let fake = Arc::new(FakeKeyring::default());
    let source = keyring(&fake);
    source
        .store("42", "prod-db", "password", &secret(b"mine"))
        .unwrap();
    source
        .store("43", "prod-db", "password", &secret(b"namesake"))
        .unwrap();
    fake.seed(&NAME_ONLY_PASSWORD, b"by-name");
    let read = |id: &str| {
        let source = KeyringSource::with_backend(id, "prod-db", fake.clone());
        source.lookup(id, "password").unwrap().to_vec()
    };

    let name_only = listed(&fake, None);
    saved(&fake).change(&name_only, &secret(b"new")).unwrap();
    assert_eq!(read("42"), b"mine");
    assert_eq!(read("43"), b"namesake");
    assert_eq!(read("77"), b"new", "no entry of its own");

    let mine = listed(&fake, Some("42"));
    saved(&fake).change(&mine, &secret(b"changed")).unwrap();
    assert_eq!(read("42"), b"changed");
    assert_eq!(read("43"), b"namesake");

    saved(&fake).forget(&name_only).unwrap();
    assert_eq!(fake.len(), 2);
    assert_eq!(read("42"), b"changed");
    saved(&fake).forget(&mine).unwrap();
    assert_eq!(fake.len(), 1);
    assert_eq!(read("43"), b"namesake");
}

#[test]
fn an_entry_that_is_gone_is_reported_and_not_brought_back() {
    let fake = Arc::new(FakeKeyring::default());
    fake.seed(&NAME_ONLY_PASSWORD, b"by-name");
    let entry = listed(&fake, None);
    saved(&fake).forget(&entry).unwrap();
    let changed = saved(&fake).change(&entry, &secret(b"new"));
    assert!(matches!(changed, Err(CredentialError::Missing)));
    let forgotten = saved(&fake).forget(&entry);
    assert!(matches!(forgotten, Err(CredentialError::Missing)));
    assert_eq!(fake.len(), 0);
}

/// A search of a locked collection finds nothing and reports nothing.
#[test]
fn a_connect_unlocks_a_locked_keyring_before_searching_it() {
    let fake = Arc::new(FakeKeyring::default());
    fake.seed(&NAME_ONLY_PASSWORD, b"stored");
    fake.lock_collection();

    // Only a connect may put a dialog in front of the user.
    assert!(keyring(&fake).lookup("42", "password").is_none());
    assert_eq!(fake.unlock_requests(), 0);

    for _ in 0..2 {
        let source = keyring(&fake).unlocking(UnlockOnce::default());
        let found = source.lookup("42", "password").expect("unlocked");
        assert_eq!(&*found, b"stored");
        assert_eq!(source.trouble(), None);
        assert_eq!(fake.unlock_requests(), 1);
    }
}

#[test]
fn a_refused_unlock_is_a_miss_and_is_asked_once_per_connect() {
    let fake = FakeKeyring::stays_locked("prompt dismissed");
    fake.seed(&NAME_ONLY_PASSWORD, b"stored");
    let once = UnlockOnce::default();
    let jump = keyring_for(&fake, "7", "bastion").unlocking(once.clone());
    let target = keyring(&fake).unlocking(once);

    assert!(jump.lookup("7", "password").is_none());
    assert!(target.lookup("42", "password").is_none());
    assert!(target.lookup("42", "key_passphrase").is_none());

    assert_eq!(fake.unlock_requests(), 1);
    assert_eq!(target.trouble(), Some(KeyringTrouble::Locked));
}

#[test]
fn refusing_to_unlock_the_keyring_changes_nothing() {
    let fake = Arc::new(FakeKeyring {
        locked: Some("prompt dismissed"),
        ..Default::default()
    });
    fake.seed(&NAME_ONLY_PASSWORD, b"by-name");
    let entry = listed(&fake, None);
    for refused in [
        saved(&fake).change(&entry, &secret(b"new")),
        saved(&fake).forget(&entry),
    ] {
        match refused {
            Err(CredentialError::StoreError(reason)) => assert!(reason.contains("dismissed")),
            other => panic!("expected StoreError, got {other:?}"),
        }
    }
    assert_eq!(
        &*keyring(&fake).lookup("42", "password").unwrap(),
        b"by-name"
    );
}

#[test]
fn an_unreachable_keyring_is_not_an_empty_list() {
    let fake = FakeKeyring::broken("no Secret Service on the bus");
    assert!(matches!(
        saved(&fake).list(),
        Err(CredentialError::Unavailable(_))
    ));
}

#[test]
fn delete_entry_failures_are_store_errors() {
    let source = keyring(&FakeKeyring::broken("no Secret Service on the bus"));
    assert!(matches!(
        source.delete_entry("42", "password"),
        Err(CredentialError::StoreError(_))
    ));
}

#[test]
fn available_tells_unreachable_from_empty() {
    assert!(keyring(&Arc::new(FakeKeyring::default())).available());
    assert!(!keyring(&FakeKeyring::broken("no Secret Service on the bus")).available());
}

#[test]
fn for_session_carries_the_id_the_auth_chain_uses() {
    assert_eq!(
        CredentialManager::new(vec![]).session_id(),
        LIVE_CONNECT_SESSION_ID
    );
    assert_eq!(
        CredentialManager::for_session("42", vec![]).session_id(),
        "42"
    );
}

#[test]
fn keyring_debug_never_shows_stored_secrets() {
    let fake = Arc::new(FakeKeyring::default());
    let source = keyring(&fake);
    source
        .store("42", "prod-db", "password", &secret(b"test-secret"))
        .unwrap();
    let debug = format!("{source:?}");
    assert!(debug.contains("42") && debug.contains("prod-db"));
    assert!(!debug.contains("test-secret"));

    let mgr = CredentialManager::for_session("42", vec![Box::new(source)]);
    let debug = format!("{mgr:?}");
    assert!(debug.contains("keyring") && debug.contains("42"));
    assert!(!debug.contains("test-secret"));
}
