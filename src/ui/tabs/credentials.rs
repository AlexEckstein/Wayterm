//! The session's credential chain (doc 05) with the
//! challenge dialog as its prompt. The chain's order and wording are
//! display-free, in `transport::credentials`.

use zeroize::Zeroizing;

use crate::store::SessionStore;
use crate::store::credential_settings::CredentialSettings;
use crate::transport::auth::Identities;
use crate::transport::credentials::{
    CredentialManager, KeyringSource, UnlockOnce, credential_sources, prompt_instructions,
    prompt_source,
};
use crate::ui::dialogs::auth::{self, Challenge};

/// Keyring first, then Bitwarden when enabled, then a one-field challenge
/// dialog (doc 05), for saved session `session_id`, which may also sign in
/// with the user's agent and default keys (doc 04 §Keys and agents). The
/// settings come from `store`; without one (a page opened with no store)
/// Bitwarden stays off.
// used by ui::tabs::vnc and ui::tabs::rdp
pub(crate) fn credential_manager(
    session_id: i64,
    session_name: &str,
    store: Option<&SessionStore>,
) -> CredentialManager {
    let settings = store.map(CredentialSettings::load).unwrap_or_default();
    credential_manager_with(session_id, session_name, &settings, &UnlockOnce::default())
}

/// [`credential_manager`] with the settings given. The hops of one connect
/// share `unlock`, so that the user is asked to unlock the keyring once.
pub(super) fn credential_manager_with(
    session_id: i64,
    session_name: &str,
    settings: &CredentialSettings,
    unlock: &UnlockOnce,
) -> CredentialManager {
    let session_id = session_id.to_string();
    let keyring = KeyringSource::new(&session_id, session_name).unlocking(unlock.clone());
    manager(
        &session_id,
        session_name,
        settings,
        keyring,
        challenge_dialog(session_name),
    )
}

/// The chain over `keyring`, ending with `ask`: it gets the field's label and
/// the line that says why the user is asked.
fn manager(
    session_id: &str,
    session_name: &str,
    settings: &CredentialSettings,
    keyring: KeyringSource,
    ask: impl Fn(&'static str, Option<&'static str>) -> Option<Zeroizing<String>>
    + Send
    + Sync
    + 'static,
) -> CredentialManager {
    let watched = keyring.clone();
    let prompt = prompt_source(move |label| {
        // Asked here and not above: the prompt is off the GTK thread, and by
        // now the lookups may have unlocked the keyring.
        ask(label, prompt_instructions(watched.trouble()))
    });
    let bitwarden_bin = settings
        .bitwarden_enabled
        .then_some(settings.bitwarden_bin.as_str());
    CredentialManager::for_session(
        session_id,
        credential_sources(
            bitwarden_bin,
            session_name,
            Box::new(keyring),
            Box::new(prompt),
        ),
    )
    .with_identities(Identities::from_env())
}

/// The challenge dialog with one masked field.
fn challenge_dialog(
    session_name: &str,
) -> impl Fn(&'static str, Option<&'static str>) -> Option<Zeroizing<String>> + Send + Sync + 'static
{
    let name = session_name.to_string();
    move |label, instructions| {
        let challenge = Challenge::own(label, instructions);
        let name = name.clone();
        auth::run_on_gtk_main_thread(move || {
            auth::run_challenges(&name, &auth::own_heading(&name), &challenge)
        })
        .flatten()
        .and_then(|answers| answers.into_iter().next())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::transport::credentials::tests::{FakeKeyring, keyring_for};
    use crate::transport::credentials::{KEYRING_LOCKED_HINT, KEYRING_UNAVAILABLE_HINT};

    #[test]
    fn the_prompt_says_that_the_keyring_is_locked() {
        let fake = FakeKeyring::stays_locked("prompt dismissed");
        let keyring = keyring_for(&fake, "42", "prod").unlocking(UnlockOnce::default());
        let told = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&told);
        let settings = CredentialSettings::default();
        let mgr = manager("42", "prod", &settings, keyring, move |_, instructions| {
            log.lock().unwrap().push(instructions);
            None
        });

        assert!(mgr.lookup_saved("password").is_none());
        assert!(mgr.ask("password").is_none());

        assert_eq!(*told.lock().unwrap(), [Some(KEYRING_LOCKED_HINT)]);
        assert_eq!(fake.unlock_requests(), 1);
    }

    /// The GTK thread builds the chain, so building it must not wait for the
    /// keyring; the prompt runs off that thread.
    #[test]
    fn only_the_prompt_waits_for_the_keyring() {
        let fake = FakeKeyring::broken("no Secret Service on the bus");
        let told = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&told);
        let keyring = keyring_for(&fake, "42", "prod");
        let settings = CredentialSettings::default();

        let mgr = manager("42", "prod", &settings, keyring, move |_, instructions| {
            log.lock().unwrap().push(instructions);
            None
        });
        assert_eq!(fake.calls(), 0, "asked while the chain was built");

        assert!(mgr.ask("password").is_none());
        assert_eq!(*told.lock().unwrap(), [Some(KEYRING_UNAVAILABLE_HINT)]);
    }

    #[test]
    fn the_manager_reads_the_store_and_ends_with_the_prompt() {
        let store = SessionStore::in_memory().unwrap();
        let debug = |mgr: CredentialManager| format!("{mgr:?}");
        assert!(
            debug(credential_manager(42, "prod", Some(&store)))
                .contains(r#"["keyring", "prompt"]"#)
        );
        crate::ui::settings::credentials::save_enabled(&store, true).unwrap();
        assert!(
            debug(credential_manager(42, "prod", Some(&store)))
                .contains(r#"["keyring", "bitwarden", "prompt"]"#)
        );
        assert!(debug(credential_manager(42, "prod", None)).contains(r#"["keyring", "prompt"]"#));
    }

    /// Names the paths only; nothing is opened.
    #[test]
    fn the_manager_may_use_the_users_default_keys() {
        let identities = format!("{:?}", credential_manager(42, "prod", None).identities());
        assert!(identities.contains(".ssh/id_ed25519"), "{identities}");
    }
}
