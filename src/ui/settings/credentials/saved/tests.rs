use std::sync::Arc;

use super::*;
use crate::store::model::SessionConfig;
use crate::transport::credentials::tests::{
    FakeKeyring, NAME_ONLY_PASSWORD, keyring, saved, secret,
};
use crate::transport::credentials::{CredentialSource, KeyringSource};

/// A store whose one session is named "prod-db", and its id.
pub(super) fn store_with_session() -> (SessionStore, String) {
    let store = SessionStore::in_memory().unwrap();
    let id = store
        .insert_session(&SessionConfig {
            name: "prod-db".into(),
            ..Default::default()
        })
        .unwrap();
    (store, id.to_string())
}

pub(super) fn save(fake: &Arc<FakeKeyring>, id: &str, name: &str, secret_type: &str) {
    keyring(fake)
        .store(id, name, secret_type, &secret(b"test-secret"))
        .unwrap();
}

#[test]
fn rows_name_the_session_and_say_who_uses_the_entry() {
    let (store, id) = store_with_session();
    let fake = Arc::new(FakeKeyring::default());
    save(&fake, "900", "Zeta, deleted", "vnc_password");
    save(&fake, &id, "name before a rename", "password");
    save(&fake, &id, "prod-db", "key_passphrase");
    fake.seed(&NAME_ONLY_PASSWORD, b"test-secret");

    let rows = rows(saved(&fake).list().unwrap(), &store);
    let shown: Vec<(&str, &str, Option<&str>)> = rows
        .iter()
        .map(|row| (row.session.as_str(), row.kind.as_str(), row.note))
        .collect();
    assert_eq!(
        shown,
        [
            ("prod-db", "SSH password", None),
            ("prod-db", "SSH password", Some(SHARED_NOTE)),
            ("prod-db", "key passphrase", None),
            ("Zeta, deleted", "VNC password", Some(NO_SESSION_NOTE)),
        ]
    );
    assert_eq!(rows[0].describe(), "the SSH password for prod-db");
}

#[test]
fn a_store_that_cannot_be_read_does_not_call_an_entry_unused() {
    let fake = Arc::new(FakeKeyring::default());
    save(&fake, "7", "prod-db", "password");
    let entry = saved(&fake).list().unwrap().remove(0);
    let row = SavedRow::new(entry, &|_| Err(rusqlite::Error::InvalidQuery));
    assert_eq!((row.session.as_str(), row.note), ("prod-db", None));
}

#[test]
fn a_new_secret_must_be_typed_the_same_twice() {
    assert_eq!(check_typed("", ""), (false, ""));
    assert_eq!(check_typed("abc", ""), (false, ""));
    assert_eq!(check_typed("abc", "ab"), (false, "The two do not match."));
    assert_eq!(check_typed("", "ab"), (false, "The two do not match."));
    assert_eq!(check_typed(" abc", " abc"), (true, ""));
}

pub(super) fn stored(fake: &Arc<FakeKeyring>, id: &str, secret_type: &str) -> Option<Vec<u8>> {
    let source: KeyringSource = keyring(fake);
    source.lookup(id, secret_type).map(|found| found.to_vec())
}
