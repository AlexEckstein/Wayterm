//! Pushing the stored rows to the running app (doc 13): [`apply`] installs
//! every page's values, and [`save_and_apply`] saves one row, warns with its
//! key when the store refuses, and applies on success.

use crate::store::SessionStore;
use crate::terminal::{
    DEFAULT_COLOR_SCHEME_SETTING, GHOSTTY_COLOR_SCHEME_SETTING, VTE_COLOR_SCHEME_SETTING,
};
use crate::ui::panels::sftp_sidebar;
use crate::ui::tabs::resilience;
use crate::ui::{appearance, status_bar};

use super::customize;
use super::general::backend;

/// Push the stored values to the modules that act on them, at startup and
/// after every change. `minimize_to_tray` needs no push: the close handler
/// reads it at each close.
pub fn apply(store: &SessionStore) {
    resilience::install_settings(
        store.flag(resilience::CONFIRM_CLOSE_SETTING),
        store.flag(resilience::RECONNECT_ON_DROP_SETTING),
    );
    sftp_sidebar::install_settings(store.flag(sftp_sidebar::SFTP_ON_CONNECT_SETTING));
    sftp_sidebar::install_columns(sftp_sidebar::Columns::from_setting(
        store.setting(sftp_sidebar::SFTP_COLUMNS_SETTING).as_deref(),
    ));
    crate::terminal::install_backend_preference(backend(store));
    appearance::install_schemes(
        store.setting(DEFAULT_COLOR_SCHEME_SETTING),
        store.setting(VTE_COLOR_SCHEME_SETTING),
        store.setting(GHOSTTY_COLOR_SCHEME_SETTING),
    );
    appearance::install_terminal_defaults(customize::terminal_defaults(store));
    status_bar::install_items(customize::status_bar_items(store));
}

pub(super) fn save_and_apply(
    store: &SessionStore,
    key: &str,
    save: impl FnOnce(&SessionStore) -> rusqlite::Result<()>,
) {
    if let Err(err) = save(store) {
        tracing::warn!(key = %key, error = %err, "failed to save setting");
        return;
    }
    apply(store);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A save that fails is logged with its key, and nothing is applied:
    /// the function returns before it would need a display.
    #[test]
    fn a_failed_save_is_logged_with_its_key() {
        let store = SessionStore::in_memory().unwrap();

        let (buffer, guard) = crate::logging::tests::capture(None);
        save_and_apply(&store, "default_font_size", |_| {
            Err(rusqlite::Error::InvalidQuery)
        });
        drop(guard);
        let output = buffer.contents();
        let failed = output
            .lines()
            .find(|line| line.contains("failed to save setting"))
            .unwrap_or_else(|| panic!("no save failure logged: {output}"));
        assert!(failed.contains("WARN"), "{failed}");
        assert!(failed.contains("key=default_font_size"), "{failed}");
    }
}
