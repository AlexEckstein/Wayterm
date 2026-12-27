//! The session's credential chain (doc 05) with the
//! challenge dialog as its prompt. The chain's order and wording are
//! display-free, in `transport::credentials`.

use crate::store::SessionStore;
use crate::transport::auth::Identities;
use crate::transport::credentials::{
    CredentialManager, KeyringSource, PromptSource, credential_sources, prompt_instructions,
    prompt_source,
};
use crate::ui::dialogs::auth::{self, Challenge};
use crate::ui::settings::credentials::CredentialSettings;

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
    credential_manager_with(session_id, session_name, &settings)
}

/// [`credential_manager`] with the settings given.
pub(super) fn credential_manager_with(
    session_id: i64,
    session_name: &str,
    settings: &CredentialSettings,
) -> CredentialManager {
    let session_id = session_id.to_string();
    let keyring = KeyringSource::new(&session_id, session_name);
    let keyring_unreachable = !keyring.available();
    let prompt = dialog_prompt(session_name, prompt_instructions(keyring_unreachable));
    let bitwarden_bin = settings
        .bitwarden_enabled
        .then_some(settings.bitwarden_bin.as_str());
    CredentialManager::for_session(
        &session_id,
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
fn dialog_prompt(session_name: &str, instructions: Option<&'static str>) -> PromptSource {
    let name = session_name.to_string();
    prompt_source(move |label| {
        let challenge = Challenge::own(label, instructions);
        let name = name.clone();
        auth::run_on_gtk_main_thread(move || {
            auth::run_challenges(&name, &auth::own_heading(&name), &challenge)
        })
        .flatten()
        .and_then(|answers| answers.into_iter().next())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
