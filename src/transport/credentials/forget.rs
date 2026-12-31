//! Removing a deleted session's secrets from the keyring (doc 05
//! §Saving and deleting).

use super::{CredentialError, CredentialSource, KeyringSource, KeyringTrouble, UnlockOnce};

/// Every secret type a session can have in the keyring (doc 05
/// §Keyring).
const SECRET_TYPES: [&str; 4] = ["password", "key_passphrase", "vnc_password", "rdp_password"];

/// Remove a deleted session's keyring entries, one per secret type. A
/// failure is logged and the rest still run: keyring trouble never blocks
/// a delete. Returns how many deletions failed.
fn delete_keyring_entries(
    session_id: i64,
    delete: &dyn Fn(&str, &str) -> Result<(), CredentialError>,
) -> usize {
    let session_id = session_id.to_string();
    SECRET_TYPES
        .iter()
        .filter(|secret_type| match delete(&session_id, secret_type) {
            Ok(()) => false,
            Err(err) => {
                tracing::warn!(
                    session = %session_id,
                    secret_type = %secret_type,
                    error = %err,
                    "failed to delete a keyring entry"
                );
                true
            }
        })
        .count()
}

/// [`delete_keyring_entries`] against the OS keyring.
pub fn forget_session_secrets(session_id: i64) -> usize {
    let source = KeyringSource::new(&session_id.to_string(), "");
    forget_secrets_in(source, session_id)
}

/// Delete the session's entries from `source`'s keyring, probed once rather
/// than per secret type. An unreachable keyring has nothing to delete
/// (same semantics as a lookup miss, doc 05). A locked one is unlocked first,
/// asking once; if it stays locked, the entries stay in it. Returns how many
/// secret types may be left behind.
fn forget_secrets_in(source: KeyringSource, session_id: i64) -> usize {
    if !source.available() {
        return 0;
    }
    let source = source.unlocking(UnlockOnce::default());
    // A locked keyring finds nothing and reports nothing, so deleting from it
    // would pass over every entry. Only a lookup asks for the unlock, and one
    // for no secret type reads no secret.
    if source.trouble() == Some(KeyringTrouble::Locked) {
        source.lookup(&session_id.to_string(), "");
        if source.trouble() == Some(KeyringTrouble::Locked) {
            tracing::warn!(
                session = session_id,
                "the keyring stays locked; the session's secrets were left in it"
            );
            return SECRET_TYPES.len();
        }
    }
    delete_keyring_entries(session_id, &|id, secret_type| {
        source.delete_entry(id, secret_type)
    })
}

#[cfg(test)]
mod keyring_cleanup_tests {
    use std::cell::RefCell;
    use std::sync::Arc;

    use super::*;
    use crate::transport::credentials::tests::{FakeKeyring, keyring_for, secret};

    /// `fake` with a password saved for session 42.
    fn holding_a_password(fake: Arc<FakeKeyring>) -> Arc<FakeKeyring> {
        keyring_for(&fake, "42", "web")
            .store("42", "web", "password", &secret(b"test-secret"))
            .unwrap();
        fake
    }

    #[test]
    fn every_secret_type_is_deleted_for_the_session() {
        let calls = RefCell::new(Vec::new());
        let failed = delete_keyring_entries(42, &|id, secret_type| {
            calls.borrow_mut().push(format!("{id}:{secret_type}"));
            Ok(())
        });
        assert_eq!(failed, 0);
        assert_eq!(
            calls.into_inner(),
            [
                "42:password",
                "42:key_passphrase",
                "42:vnc_password",
                "42:rdp_password"
            ]
        );
    }

    #[test]
    fn a_failure_is_counted_and_the_rest_still_run() {
        let calls = RefCell::new(0);
        let failed = delete_keyring_entries(7, &|_, secret_type| {
            *calls.borrow_mut() += 1;
            match secret_type {
                "password" => Err(CredentialError::StoreError("locked".into())),
                "vnc_password" => Err(CredentialError::Unavailable("no keyring".into())),
                _ => Ok(()),
            }
        });
        assert_eq!(failed, 2);
        assert_eq!(calls.into_inner(), SECRET_TYPES.len());
    }

    #[test]
    fn a_failed_keyring_delete_is_logged() {
        let (buffer, guard) = crate::logging::tests::capture(None);
        let failed = delete_keyring_entries(31, &|_, secret_type| match secret_type {
            "key_passphrase" => Err(CredentialError::StoreError("locked".into())),
            _ => Ok(()),
        });
        drop(guard);
        assert_eq!(failed, 1);
        let output = buffer.contents();
        let line = output
            .lines()
            .find(|line| line.contains("failed to delete a keyring entry"))
            .unwrap_or_else(|| panic!("no keyring delete line in: {output}"));
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains("session=31"), "{line}");
        assert!(line.contains("secret_type=key_passphrase"), "{line}");
        assert!(line.contains("credential store error: locked"), "{line}");
    }

    #[test]
    fn a_locked_keyring_is_unlocked_before_its_entries_are_deleted() {
        let fake = holding_a_password(Arc::default());
        fake.lock_collection();
        assert_eq!(forget_secrets_in(keyring_for(&fake, "42", ""), 42), 0);
        assert_eq!(fake.unlock_requests(), 1);
        assert_eq!(fake.len(), 0);
    }

    #[test]
    fn a_keyring_that_stays_locked_keeps_the_entries_and_says_so() {
        let fake = holding_a_password(FakeKeyring::stays_locked("prompt dismissed"));
        let (buffer, guard) = crate::logging::tests::capture(None);
        let failed = forget_secrets_in(keyring_for(&fake, "42", ""), 42);
        drop(guard);
        assert_eq!(failed, SECRET_TYPES.len());
        assert_eq!(fake.unlock_requests(), 1);
        assert_eq!(fake.len(), 1);
        let output = buffer.contents();
        let line = output
            .lines()
            .find(|line| line.contains("secrets were left in it"))
            .unwrap_or_else(|| panic!("no warning about the secrets in: {output}"));
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains("session=42"), "{line}");
        // The refused unlock is logged too, and no source comes after the
        // keyring here.
        assert!(!output.contains("next source"), "{output}");
    }

    #[test]
    fn an_unreachable_keyring_is_probed_once_and_left_alone() {
        let fake = FakeKeyring::broken("no Secret Service on the bus");
        assert_eq!(forget_secrets_in(keyring_for(&fake, "42", ""), 42), 0);
        assert_eq!(fake.calls(), 1);
        assert_eq!(fake.unlock_requests(), 0);
    }
}
