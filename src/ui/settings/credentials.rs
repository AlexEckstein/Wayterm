//! The Credentials settings page: the Bitwarden source's switch and CLI
//! path, whether the keyring and the CLI answer (doc 05 §Credential
//! sources), and the [`saved`] credentials. Every change is saved at once;
//! the chain reads the rows at each connect.
//!
//! The settings rows and the probe classification are display-free;
//! [`page`] only renders them. Unlike the General switches, a missing
//! `bitwarden.enabled` row reads as **off**: running an external CLI is
//! opt-in.

pub mod saved;

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;

use crate::store::SessionStore;
use crate::transport::credentials::{
    BitwardenStatus, KeyringSource, SavedCredentials, bitwarden_status,
};

pub use crate::store::credential_settings::{
    BITWARDEN_BIN_KEY, BITWARDEN_ENABLED_KEY, CredentialSettings, DEFAULT_BITWARDEN_BIN,
    bitwarden_bin, bitwarden_enabled, save_bin, save_enabled,
};

// ---------------------------------------------------------------------------
// Display-free data layer
// ---------------------------------------------------------------------------

/// Whether the OS keyring answers.
pub fn probe_keyring() -> bool {
    KeyringSource::new("_live_connect", "").available()
}

/// The keyring status row.
pub fn keyring_status_text(available: bool) -> &'static str {
    if available {
        "Keyring: available"
    } else {
        "Keyring: unavailable"
    }
}

/// The Bitwarden status row: one line, never vault contents.
pub fn bitwarden_status_text(status: &BitwardenStatus) -> String {
    match status {
        BitwardenStatus::Detected { state: Some(state) } if state == "unauthenticated" => {
            "Bitwarden: detected (not logged in)".to_string()
        }
        BitwardenStatus::Detected { .. } => "Bitwarden: detected".to_string(),
        BitwardenStatus::NotDetected(_) => "Bitwarden: not detected".to_string(),
    }
}

// ---------------------------------------------------------------------------
// GTK layer
// ---------------------------------------------------------------------------

/// The page widget: the Bitwarden switch and path, the two status rows, and
/// the saved credentials under the keyring's.
pub fn page(store: Rc<SessionStore>) -> gtk4::Widget {
    let settings = CredentialSettings::load(&store);

    let intro = gtk4::Label::new(Some(
        "Secrets come from the OS keyring first, then Bitwarden (when on), then a prompt. \
         Bitwarden items are named wayterm/<session name>; unlock the vault and export \
         BW_SESSION before starting Wayterm.",
    ));
    intro.set_xalign(0.0);
    intro.set_wrap(true);
    intro.add_css_class("dim-label");

    let switch = gtk4::Switch::builder()
        .active(settings.bitwarden_enabled)
        .valign(gtk4::Align::Center)
        .build();
    let bin = gtk4::Entry::builder()
        .placeholder_text(DEFAULT_BITWARDEN_BIN)
        .hexpand(true)
        .build();
    if settings.bitwarden_bin != DEFAULT_BITWARDEN_BIN {
        bin.set_text(&settings.bitwarden_bin);
    }
    let keyring_status = status_label("Keyring: checking…");
    let bitwarden_status = status_label("Bitwarden: checking…");
    let bitwarden_row = super::row(&[bitwarden_status.upcast_ref()]);
    bitwarden_row.set_visible(settings.bitwarden_enabled);

    let list = super::boxed_list();
    list.append(&labelled_row("Use Bitwarden", &switch));
    list.append(&labelled_row("Bitwarden CLI path", &bin));
    list.append(&bitwarden_row);
    list.append(&super::row(&[keyring_status.upcast_ref()]));

    probe_keyring_into(&keyring_status);
    let probe = PendingProbe::default();
    if settings.bitwarden_enabled {
        probe_bitwarden_into(&bitwarden_status, &probe, settings.bitwarden_bin.clone());
    }

    {
        let (store, row, label, bin, probe) = (
            store.clone(),
            bitwarden_row.clone(),
            bitwarden_status.clone(),
            bin.clone(),
            probe.clone(),
        );
        switch.connect_active_notify(move |switch| {
            let on = switch.is_active();
            if let Err(err) = save_enabled(&store, on) {
                tracing::warn!(key = %BITWARDEN_ENABLED_KEY, error = %err, "failed to save setting");
            }
            row.set_visible(on);
            if on {
                probe_bitwarden_into(&label, &probe, bitwarden_bin(Some(&bin.text())));
            }
        });
    }
    {
        let store = store.clone();
        bin.connect_changed(move |entry| {
            if let Err(err) = save_bin(&store, &entry.text()) {
                tracing::warn!(key = %BITWARDEN_BIN_KEY, error = %err, "failed to save setting");
            }
        });
    }
    {
        // Weak: the switch's handler holds this entry, and the two would
        // keep each other, and the store, past the window.
        let (switch, label) = (switch.downgrade(), bitwarden_status.clone());
        bin.connect_activate(move |entry| {
            if switch.upgrade().is_some_and(|switch| switch.is_active()) {
                probe_bitwarden_into(&label, &probe, bitwarden_bin(Some(&entry.text())));
            }
        });
    }

    super::scrolling_page(&[
        super::heading("Credential sources").upcast_ref(),
        intro.upcast_ref(),
        list.upcast_ref(),
        saved::section(store, SavedCredentials::default()).upcast_ref(),
    ])
}

/// title | control.
fn labelled_row(title: &str, control: &impl IsA<gtk4::Widget>) -> gtk4::ListBoxRow {
    let text = super::described(title, None, control);
    super::row(&[text.upcast_ref(), control.upcast_ref()])
}

fn status_label(text: &str) -> gtk4::Label {
    let label = gtk4::Label::new(Some(text));
    label.set_xalign(0.0);
    label
}

/// Probe off the UI thread; a failed probe reads as unavailable.
fn probe_keyring_into(label: &gtk4::Label) {
    let label = label.clone();
    glib::MainContext::default().spawn_local(async move {
        let available = on_runtime_pool(probe_keyring).await.unwrap_or(false);
        label.set_text(keyring_status_text(available));
    });
}

/// Run `call` on tokio's blocking pool: the keyring needs a runtime on its
/// thread, which GLib's pool threads lack. `None` without a runtime, or when
/// `call` panicked.
pub(crate) async fn on_runtime_pool<T: Send + 'static>(
    call: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    runtime.spawn_blocking(call).await.ok()
}

/// The Bitwarden row's check still under way, if any.
type PendingProbe = Rc<RefCell<Option<glib::JoinHandle<()>>>>;

/// Run `<bin> status` off the UI thread and show the one-line result. It
/// takes `pending`'s place, so only the newest check writes `label`.
fn probe_bitwarden_into(label: &gtk4::Label, pending: &PendingProbe, bin: String) {
    label.set_text("Bitwarden: checking…");
    let label = label.clone();
    let check = glib::MainContext::default().spawn_local(async move {
        let status = gtk4::gio::spawn_blocking(move || bitwarden_status(&bin))
            .await
            .unwrap_or_else(|_| BitwardenStatus::NotDetected("probe failed".into()));
        label.set_text(&bitwarden_status_text(&status));
    });
    if let Some(older) = pending.replace(Some(check)) {
        older.abort();
    }
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::ui::gtk_tests::FatalWarnings;
    use crate::ui::settings::gtk_tests::{descendants, freed_with_its_window, wait_for};

    /// No runtime is entered, so the page reaches no keyring.
    pub(in crate::ui) fn closing_the_window_frees_the_page() {
        let _fatal = FatalWarnings::new();
        let store = Rc::new(SessionStore::in_memory().unwrap());
        freed_with_its_window(page(Rc::clone(&store)));
        assert_eq!(Rc::strong_count(&store), 1, "the store is still held");
    }

    /// An executable shell script standing in for `bw`.
    fn fake_bw(dir: &Path, name: &str, script: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// A check that answers after a newer one leaves that one's answer.
    pub(in crate::ui) fn only_the_newest_bitwarden_check_is_shown() {
        let _fatal = FatalWarnings::new();
        let dir = tempfile::tempdir().unwrap();
        let (started, done) = (dir.path().join("started"), dir.path().join("done"));
        let slow = fake_bw(
            dir.path(),
            "slow",
            &format!(
                ": > '{}'\nsleep 1\necho '{{\"status\":\"unauthenticated\"}}'\n: > '{}'",
                started.display(),
                done.display()
            ),
        );
        let fast = fake_bw(dir.path(), "fast", "echo '{\"status\":\"locked\"}'");

        let store = Rc::new(SessionStore::in_memory().unwrap());
        save_enabled(&store, true).unwrap();
        save_bin(&store, &slow).unwrap();
        let page = page(store);
        let mut labels: Vec<gtk4::Label> = Vec::new();
        descendants(&page, &mut labels);
        let status = labels
            .into_iter()
            .find(|label| label.text().starts_with("Bitwarden:"))
            .unwrap();
        let mut entries: Vec<gtk4::Entry> = Vec::new();
        descendants(&page, &mut entries);

        // The path is changed while the first check still runs.
        wait_for(|| started.exists());
        entries[0].set_text(&fast);
        entries[0].emit_activate();
        let newest = bitwarden_status_text(&BitwardenStatus::Detected {
            state: Some("locked".into()),
        });
        wait_for(|| status.text() == newest);
        wait_for(|| done.exists());
        // The slow check's answer follows its script's end.
        let answered = Instant::now() + Duration::from_millis(500);
        wait_for(|| Instant::now() > answered);
        assert_eq!(status.text(), newest, "an older check had the last word");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_keyring_probe_runs_inside_the_runtime() {
        let in_runtime = || tokio::runtime::Handle::try_current().is_ok();
        assert_eq!(on_runtime_pool(in_runtime).await, Some(true));
        let panicked: Option<bool> = on_runtime_pool(|| panic!("probe failed")).await;
        assert_eq!(panicked, None);
    }

    #[test]
    fn status_texts() {
        assert_eq!(keyring_status_text(true), "Keyring: available");
        assert_eq!(keyring_status_text(false), "Keyring: unavailable");
        let detected = |state: Option<&str>| BitwardenStatus::Detected {
            state: state.map(str::to_string),
        };
        assert_eq!(
            bitwarden_status_text(&detected(Some("locked"))),
            "Bitwarden: detected"
        );
        assert_eq!(
            bitwarden_status_text(&detected(Some("unauthenticated"))),
            "Bitwarden: detected (not logged in)"
        );
        assert_eq!(
            bitwarden_status_text(&detected(None)),
            "Bitwarden: detected"
        );
        assert_eq!(
            bitwarden_status_text(&BitwardenStatus::NotDetected("x".into())),
            "Bitwarden: not detected"
        );
    }
}
