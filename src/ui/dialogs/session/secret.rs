//! The SSH group's keyring secrets: the password and the key passphrase,
//! each a masked field with a save box and, once the keyring holds it, a
//! Forget button. Nothing reaches the keyring before OK, and a typed
//! secret never reaches the session row (doc 05 §Saving and deleting).

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gtk4::prelude::*;
use zeroize::Zeroizing;

use super::model::{auth_index_for, session_type_from_index};
use crate::store::model::AuthMethod;
use crate::transport::credentials::{
    CredentialError, CredentialSource, KeyringSource, secret_types,
};

/// A secret an SSH auth method can keep in the keyring.
#[derive(Debug, PartialEq)]
pub(super) struct SshSecret {
    secret_type: &'static str,
    method: AuthMethod,
    noun: &'static str,
    label: &'static str,
}

pub(super) const PASSWORD: SshSecret = SshSecret {
    secret_type: secret_types::PASSWORD,
    method: AuthMethod::Password,
    noun: "password",
    label: "Password:",
};
pub(super) const KEY_PASSPHRASE: SshSecret = SshSecret {
    secret_type: secret_types::KEY_PASSPHRASE,
    method: AuthMethod::Key,
    noun: "passphrase",
    label: "Passphrase:",
};

/// What the keyring holds for a secret, as far as the dialog knows.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum Saved {
    /// Nothing, no answer yet, or no reachable keyring.
    #[default]
    Unknown,
    Yes,
    /// Saved, and Forget was chosen.
    ForgetOnOk,
}

/// What OK does to the keyring. Holds a secret, so it has no `Debug`.
#[derive(PartialEq)]
pub(super) enum SecretChange {
    Store(Zeroizing<Vec<u8>>),
    Forget,
}

impl SshSecret {
    pub(super) fn shows_for(&self, auth_index: u32) -> bool {
        auth_index == auth_index_for(Some(&self.method))
    }

    /// The save box's sensitivity and label: it needs a typed secret.
    pub(super) fn save_state(&self, typed: bool) -> (bool, String) {
        let noun = self.noun;
        if typed {
            (true, format!("Save {noun} to keyring"))
        } else {
            (
                false,
                format!("Save {noun} to keyring (enter {noun} to enable)"),
            )
        }
    }

    pub(super) fn placeholder(saved: Saved) -> &'static str {
        match saved {
            Saved::Unknown => "only saved to the keyring",
            Saved::Yes => "saved in the keyring; type to replace",
            Saved::ForgetOnOk => "removed from the keyring on OK",
        }
    }

    /// Only an SSH session on this secret's method changes anything. A
    /// typed secret with the box checked replaces the saved one, whether or
    /// not Forget was chosen.
    pub(super) fn change(
        &self,
        type_index: u32,
        auth_index: u32,
        save: bool,
        typed: &str,
        saved: Saved,
    ) -> Option<SecretChange> {
        if !session_type_from_index(type_index).stores_password_on_save()
            || !self.shows_for(auth_index)
        {
            return None;
        }
        if save && !typed.is_empty() {
            return Some(SecretChange::Store(Zeroizing::new(
                typed.as_bytes().to_vec(),
            )));
        }
        (saved == Saved::ForgetOnOk).then_some(SecretChange::Forget)
    }

    /// The inline line shown when `change` failed or was only half done.
    pub(super) fn error_message(&self, change: &SecretChange, err: &CredentialError) -> String {
        if matches!(err, CredentialError::StaleEntry(_)) {
            return format!("Saved the {}, but {err}", self.noun);
        }
        let verb = match change {
            SecretChange::Store(_) => "store",
            SecretChange::Forget => "remove",
        };
        format!("Could not {verb} {}: {err}", self.noun)
    }
}

/// `(session_id, session_name, secret_type)`.
pub type SecretSavedFn = Arc<dyn Fn(i64, &str, &str) -> bool + Send + Sync>;
/// `(session_id, session_name, secret_type, secret)`.
pub type StoreSecretFn =
    Arc<dyn Fn(i64, &str, &str, &Zeroizing<Vec<u8>>) -> Result<(), CredentialError> + Send + Sync>;
/// `(session_id, session_name, secret_type)`.
pub type ForgetSecretFn = Arc<dyn Fn(i64, &str, &str) -> Result<(), CredentialError> + Send + Sync>;

/// The dialog's way to the keyring, called on the blocking pool: a call may
/// wait for the user to unlock it. A store is given the name the session
/// was saved with; the other two the name it had when the dialog opened,
/// which a saved secret may be found by.
#[derive(Clone)]
pub struct SecretActions {
    pub is_saved: SecretSavedFn,
    pub store: StoreSecretFn,
    pub forget: ForgetSecretFn,
}

impl SecretActions {
    /// The OS keyring's actions.
    pub fn keyring() -> Self {
        SecretActions {
            is_saved: Arc::new(|id, name, secret_type| {
                let id = id.to_string();
                KeyringSource::new(&id, name)
                    .contains(&id, secret_type)
                    .unwrap_or_else(|err| {
                        tracing::debug!(
                            session = %id,
                            secret_type,
                            error = %err,
                            "cannot tell whether a secret is saved"
                        );
                        false
                    })
            }),
            store: Arc::new(|id, name, secret_type, secret| {
                let id = id.to_string();
                KeyringSource::new(&id, name).store(&id, name, secret_type, secret)
            }),
            forget: Arc::new(|id, name, secret_type| {
                let id = id.to_string();
                KeyringSource::new(&id, name).delete_entry(&id, secret_type)
            }),
        }
    }

    /// Carry out `change` for the session saved as `id`; an error is the
    /// line to show.
    pub(super) fn apply(
        &self,
        secret: &SshSecret,
        change: &SecretChange,
        id: i64,
        name: &str,
        opened_name: &str,
    ) -> Result<(), String> {
        match change {
            SecretChange::Store(value) => (self.store)(id, name, secret.secret_type, value),
            SecretChange::Forget => (self.forget)(id, opened_name, secret.secret_type),
        }
        .map_err(|err| secret.error_message(change, &err))
    }
}

/// One secret's rows in the SSH group.
#[derive(Clone)]
pub(super) struct SecretRows {
    pub(super) secret: &'static SshSecret,
    pub(super) rows: gtk4::Box,
    pub(super) entry: gtk4::PasswordEntry,
    pub(super) save: gtk4::CheckButton,
    pub(super) forget: gtk4::Button,
    saved: Rc<Cell<Saved>>,
}

impl SecretRows {
    pub(super) fn new(secret: &'static SshSecret) -> Self {
        let entry = gtk4::PasswordEntry::builder()
            .show_peek_icon(true)
            .hexpand(true)
            .activates_default(true)
            .build();
        let label = gtk4::Label::builder()
            .label(secret.label)
            .halign(gtk4::Align::End)
            .build();
        let forget = gtk4::Button::new();
        let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        line.append(&label);
        line.append(&entry);
        line.append(&forget);
        let save = gtk4::CheckButton::new();
        let rows = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        rows.append(&line);
        rows.append(&save);
        let this = Self {
            secret,
            rows,
            entry,
            save,
            forget,
            saved: Rc::default(),
        };
        // Neither handler may own its own widget, or `rows` around it: the
        // cycle would keep the typed secret after the dialog is gone.
        let save = this.save.clone();
        this.entry
            .connect_changed(move |entry| apply_typed(secret, entry, &save));
        let (saved, entry) = (Rc::clone(&this.saved), this.entry.clone());
        this.forget.connect_clicked(move |forget| {
            saved.set(match saved.get() {
                Saved::Yes => Saved::ForgetOnOk,
                _ => Saved::Yes,
            });
            apply_saved(secret, saved.get(), &entry, forget);
        });
        apply_typed(secret, &this.entry, &this.save);
        this.set_saved(Saved::Unknown);
        this
    }

    pub(super) fn set_saved(&self, saved: Saved) {
        self.saved.set(saved);
        apply_saved(self.secret, saved, &self.entry, &self.forget);
    }

    /// Take no secret where none is needed; one already typed stays
    /// editable, and Forget works either way.
    pub(super) fn set_needed(&self, needed: bool) {
        let typed = !self.entry.text().is_empty();
        self.entry.set_sensitive(needed || typed);
    }

    pub(super) fn change(&self, type_index: u32, auth_index: u32) -> Option<SecretChange> {
        let typed = Zeroizing::new(self.entry.text().to_string());
        self.secret.change(
            type_index,
            auth_index,
            self.save.is_active(),
            &typed,
            self.saved.get(),
        )
    }

    /// Ask off the UI thread whether session `id` has this secret saved,
    /// and show it when it does. `None` without a tokio runtime, which
    /// `is_saved` needs around it: that rules out glib's own blocking pool.
    pub(super) fn check_saved(
        &self,
        is_saved: &SecretSavedFn,
        id: i64,
        name: &str,
    ) -> Option<gtk4::glib::JoinHandle<()>> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let (is_saved, name) = (Arc::clone(is_saved), name.to_string());
        let secret_type = self.secret.secret_type;
        let answer = runtime.spawn_blocking(move || is_saved(id, &name, secret_type));
        let rows = self.clone();
        let show = async move {
            if answer.await.unwrap_or(false) {
                rows.set_saved(Saved::Yes);
            }
        };
        Some(gtk4::glib::MainContext::default().spawn_local(show))
    }
}

/// The box follows whether a secret is typed; clearing it unchecks it.
fn apply_typed(secret: &SshSecret, entry: &gtk4::PasswordEntry, save: &gtk4::CheckButton) {
    let typed = !entry.text().is_empty();
    let (sensitive, label) = secret.save_state(typed);
    save.set_sensitive(sensitive);
    save.set_label(Some(&label));
    if !typed {
        save.set_active(false);
    }
}

fn apply_saved(
    secret: &SshSecret,
    saved: Saved,
    entry: &gtk4::PasswordEntry,
    forget: &gtk4::Button,
) {
    entry.set_placeholder_text(Some(SshSecret::placeholder(saved)));
    forget.set_visible(saved != Saved::Unknown);
    let noun = secret.noun;
    let (label, tooltip) = match saved {
        Saved::ForgetOnOk => ("Keep", format!("Keep the saved {noun}")),
        _ => (
            "Forget",
            format!("Remove the saved {noun} from the keyring on OK"),
        ),
    };
    forget.set_label(label);
    forget.set_tooltip_text(Some(&tooltip));
}
