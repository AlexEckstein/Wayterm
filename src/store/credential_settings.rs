//! The Bitwarden settings rows, read when a credential chain is built and
//! written by the Settings page (doc 05 §Settings, doc 13 §Settings rows).

use crate::store::SessionStore;

/// `1` turns the Bitwarden source on; anything else (or no row) is off.
pub const BITWARDEN_ENABLED_KEY: &str = "bitwarden.enabled";
/// The `bw` binary to run; blank or missing means [`DEFAULT_BITWARDEN_BIN`].
pub const BITWARDEN_BIN_KEY: &str = "bitwarden.bin";
pub const DEFAULT_BITWARDEN_BIN: &str = "bw";

/// The credential settings the chain is built from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialSettings {
    pub bitwarden_enabled: bool,
    pub bitwarden_bin: String,
}

impl Default for CredentialSettings {
    fn default() -> Self {
        Self {
            bitwarden_enabled: false,
            bitwarden_bin: DEFAULT_BITWARDEN_BIN.to_string(),
        }
    }
}

impl CredentialSettings {
    /// The stored rows; an unreadable row counts as missing.
    pub fn load(store: &SessionStore) -> Self {
        Self {
            bitwarden_enabled: bitwarden_enabled(store.setting(BITWARDEN_ENABLED_KEY).as_deref()),
            bitwarden_bin: bitwarden_bin(store.setting(BITWARDEN_BIN_KEY).as_deref()),
        }
    }
}

/// Opt-in: only an explicit `1` (or `true`/`yes`/`on`) enables.
pub fn bitwarden_enabled(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// The trimmed path, or the default when blank or missing.
pub fn bitwarden_bin(raw: Option<&str>) -> String {
    match raw.map(str::trim) {
        Some(bin) if !bin.is_empty() => bin.to_string(),
        _ => DEFAULT_BITWARDEN_BIN.to_string(),
    }
}

pub fn save_enabled(store: &SessionStore, on: bool) -> rusqlite::Result<()> {
    store.set_setting(BITWARDEN_ENABLED_KEY, if on { "1" } else { "0" })
}

pub fn save_bin(store: &SessionStore, bin: &str) -> rusqlite::Result<()> {
    store.set_setting(BITWARDEN_BIN_KEY, bin.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_off_and_bw() {
        let store = SessionStore::in_memory().unwrap();
        assert_eq!(
            CredentialSettings::load(&store),
            CredentialSettings::default()
        );
        assert!(!CredentialSettings::default().bitwarden_enabled);
        assert_eq!(CredentialSettings::default().bitwarden_bin, "bw");
    }

    #[test]
    fn saved_rows_load_back() {
        let store = SessionStore::in_memory().unwrap();
        save_enabled(&store, true).unwrap();
        save_bin(&store, "  /opt/bw/bin/bw ").unwrap();
        assert_eq!(
            store.get_setting(BITWARDEN_ENABLED_KEY).unwrap().as_deref(),
            Some("1")
        );
        assert_eq!(
            CredentialSettings::load(&store),
            CredentialSettings {
                bitwarden_enabled: true,
                bitwarden_bin: "/opt/bw/bin/bw".into(),
            }
        );
        save_enabled(&store, false).unwrap();
        save_bin(&store, "").unwrap();
        assert_eq!(
            CredentialSettings::load(&store),
            CredentialSettings::default()
        );
    }

    #[test]
    fn enabled_is_opt_in() {
        assert!(!bitwarden_enabled(None));
        assert!(!bitwarden_enabled(Some("")));
        assert!(!bitwarden_enabled(Some("0")));
        assert!(!bitwarden_enabled(Some("maybe")));
        assert!(bitwarden_enabled(Some("1")));
        assert!(bitwarden_enabled(Some(" On ")));
    }

    #[test]
    fn blank_bin_falls_back_to_bw() {
        assert_eq!(bitwarden_bin(None), "bw");
        assert_eq!(bitwarden_bin(Some("   ")), "bw");
        assert_eq!(bitwarden_bin(Some(" /usr/bin/bw ")), "/usr/bin/bw");
    }
}
