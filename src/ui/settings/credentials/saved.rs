//! The Saved credentials table: the keyring entries Wayterm can use, each
//! with Change and Forget (doc 05 §Saved credentials). No secret is read or
//! shown; a new one is typed blind, twice.

use std::rc::{Rc, Weak};

use gtk4::glib;
use gtk4::prelude::*;
use zeroize::Zeroizing;

use super::on_runtime_pool;
use crate::store::SessionStore;
use crate::transport::credentials::{
    CredentialError, SavedCredential, SavedCredentials, secret_types,
};
use crate::ui::settings::{boxed_list, heading, row};
use crate::ui::widgets::{
    Modal, confirm, dim_label, error_label, ok_cancel_row, set_margins, window_of, wrapped_label,
};

// ---------------------------------------------------------------------------
// Display-free data layer
// ---------------------------------------------------------------------------

pub const NOTHING_SAVED: &str = "No saved credentials";
/// Notes under a session's name.
pub const SHARED_NOTE: &str = "Used by every session with this name";
pub const NO_SESSION_NOTE: &str = "No matching session in Wayterm";

/// One table row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedRow {
    pub entry: SavedCredential,
    pub session: String,
    pub note: Option<&'static str>,
    pub kind: String,
}

impl SavedRow {
    /// `session_name` answers with a session's current name, and `Ok(None)`
    /// when there is no such session.
    fn new(
        entry: SavedCredential,
        session_name: &dyn Fn(&str) -> rusqlite::Result<Option<String>>,
    ) -> Self {
        let stored = entry
            .session_name()
            .unwrap_or("Unknown session")
            .to_string();
        let (session, note) = match entry.session_id().map(session_name) {
            Some(Ok(Some(current))) => (current, None),
            Some(Ok(None)) => (stored, Some(NO_SESSION_NOTE)),
            // Not knowing is no reason to call it unused.
            Some(Err(_)) => (stored, None),
            None => (stored, Some(SHARED_NOTE)),
        };
        Self {
            kind: kind(entry.secret_type()),
            entry,
            session,
            note,
        }
    }

    /// "the SSH password for prod-db"
    fn describe(&self) -> String {
        format!("the {} for {}", self.kind, self.session)
    }
}

/// A secret type as the table names it.
pub fn kind(secret_type: &str) -> String {
    match secret_type {
        secret_types::PASSWORD => "SSH password",
        secret_types::KEY_PASSPHRASE => "key passphrase",
        secret_types::VNC_PASSWORD => "VNC password",
        secret_types::RDP_PASSWORD => "RDP password",
        "" => "secret",
        other => other,
    }
    .to_string()
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The table's rows, by session name.
pub fn rows(entries: Vec<SavedCredential>, store: &SessionStore) -> Vec<SavedRow> {
    let session_name = |id: &str| {
        let Ok(id) = id.parse() else {
            return Ok(None);
        };
        match store.get_session(id) {
            Ok(session) => Ok(Some(session.name)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err),
        }
    };
    let mut rows: Vec<SavedRow> = entries
        .into_iter()
        .map(|entry| SavedRow::new(entry, &session_name))
        .collect();
    rows.sort_by_cached_key(|row| (row.session.to_lowercase(), row.kind.clone()));
    rows
}

/// Whether the typed secret can be saved, and what to say when it cannot.
pub(crate) fn check_typed(typed: &str, repeated: &str) -> (bool, &'static str) {
    if typed == repeated {
        (!typed.is_empty(), "")
    } else if repeated.is_empty() {
        (false, "")
    } else {
        (false, "The two do not match.")
    }
}

// ---------------------------------------------------------------------------
// GTK layer
// ---------------------------------------------------------------------------

/// The table under its heading. The keyring is listed each time it comes
/// into view, so that a secret saved in the session dialog shows.
pub fn section(store: Rc<SessionStore>, keyring: SavedCredentials) -> gtk4::Box {
    let table = Rc::new(Table {
        store,
        keyring,
        list: boxed_list(),
        status: dim_label(""),
        error: error_label(),
    });
    let section = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    section.set_margin_top(12);
    section.append(&heading("Saved credentials"));
    let intro = wrapped_label(
        "What Wayterm can use from the keyring. An entry can be changed or forgotten, \
         but its secret is never shown.",
    );
    intro.add_css_class("dim-label");
    section.append(&intro);
    section.append(&table.status);
    section.append(&table.error);
    section.append(&table.list);
    table.report(Ok(""));
    // The section owns the table, and the rows' buttons only point at it:
    // its widgets go with the window.
    section.connect_map(move |_| {
        table.report(Ok(""));
        table.reload();
    });
    section
}

struct Table {
    store: Rc<SessionStore>,
    keyring: SavedCredentials,
    list: gtk4::ListBox,
    status: gtk4::Label,
    error: gtk4::Label,
}

impl Table {
    fn reload(self: &Rc<Self>) {
        let (table, keyring) = (Rc::clone(self), self.keyring.clone());
        glib::MainContext::default().spawn_local(async move {
            let listed = on_runtime_pool(move || keyring.list()).await;
            table.show(listed.unwrap_or_else(|| Err(no_answer())));
        });
    }

    fn show(self: &Rc<Self>, listed: Result<Vec<SavedCredential>, CredentialError>) {
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        let rows = match listed {
            Ok(entries) => rows(entries, &self.store),
            Err(err) => {
                tracing::warn!(error = %err, "failed to list the saved credentials");
                let text = format!("Could not list the saved credentials: {err}");
                return self.list.append(&row(&[dim_label(&text).upcast_ref()]));
            }
        };
        if rows.is_empty() {
            self.list
                .append(&row(&[dim_label(NOTHING_SAVED).upcast_ref()]));
            return;
        }
        let kinds = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
        let buttons = gtk4::SizeGroup::new(gtk4::SizeGroupMode::Horizontal);
        self.list.append(&header_row(&kinds, &buttons));
        for saved in rows {
            self.list.append(&self.entry_row(saved, &kinds, &buttons));
        }
    }

    /// session | type | Change, Forget
    fn entry_row(
        self: &Rc<Self>,
        saved: SavedRow,
        kinds: &gtk4::SizeGroup,
        buttons: &gtk4::SizeGroup,
    ) -> gtk4::ListBoxRow {
        let session = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        session.set_hexpand(true);
        session.set_valign(gtk4::Align::Center);
        session.append(&cell(&saved.session));
        if let Some(note) = saved.note {
            session.append(&dim_label(note));
        }
        let kind = cell(&capitalized(&saved.kind));
        kinds.add_widget(&kind);

        let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        actions.set_valign(gtk4::Align::Center);
        buttons.add_widget(&actions);
        let saved = Rc::new(saved);
        for (label, action) in [
            ("Change", Self::ask_change as fn(&Rc<Self>, &SavedRow)),
            ("Forget", Self::ask_forget),
        ] {
            let button = gtk4::Button::with_label(label);
            let name = format!("{label} {}", saved.describe());
            button.update_property(&[gtk4::accessible::Property::Label(&name)]);
            let (table, saved): (Weak<Self>, _) = (Rc::downgrade(self), Rc::clone(&saved));
            button.connect_clicked(move |_| {
                if let Some(table) = table.upgrade() {
                    action(&table, &saved);
                }
            });
            actions.append(&button);
        }
        row(&[
            session.upcast_ref(),
            kind.upcast_ref(),
            actions.upcast_ref(),
        ])
    }

    fn ask_change(self: &Rc<Self>, saved: &SavedRow) {
        let modal = change_dialog(window_of(&self.list).as_ref(), saved);
        if let Some(secret) = modal.run() {
            self.apply("change", "Changed", saved, move |keyring, entry| {
                keyring.change(entry, &secret)
            });
        }
    }

    fn ask_forget(self: &Rc<Self>, saved: &SavedRow) {
        let mut detail = "It is deleted from the keyring. This cannot be undone.".to_string();
        if saved.note == Some(SHARED_NOTE) {
            detail.push_str(" Every session with this name uses it.");
        }
        let (table, for_accept) = (Rc::clone(self), saved.clone());
        confirm(
            window_of(&self.list).as_ref(),
            &format!("Forget {}?", saved.describe()),
            &detail,
            "Forget",
            move || table.forget(&for_accept),
        );
    }

    fn forget(self: &Rc<Self>, saved: &SavedRow) {
        self.apply("forget", "Forgot", saved, |keyring, entry| {
            keyring.forget(entry)
        });
    }

    /// Run `write` off the UI thread, since the keyring may ask for its
    /// password; the table takes no clicks until it is done.
    fn apply(
        self: &Rc<Self>,
        verb: &'static str,
        done: &'static str,
        saved: &SavedRow,
        write: impl FnOnce(&SavedCredentials, &SavedCredential) -> Result<(), CredentialError>
        + Send
        + 'static,
    ) {
        self.report(Ok(""));
        self.list.set_sensitive(false);
        let (table, saved, keyring) = (Rc::clone(self), saved.clone(), self.keyring.clone());
        glib::MainContext::default().spawn_local(async move {
            let entry = saved.entry.clone();
            let written = on_runtime_pool(move || write(&keyring, &entry)).await;
            table.list.set_sensitive(true);
            match written.unwrap_or_else(|| Err(no_answer())) {
                Ok(()) => table.report(Ok(&format!("{done} {}.", saved.describe()))),
                Err(err) => {
                    tracing::warn!(
                        session = saved.entry.session_id(),
                        secret_type = saved.entry.secret_type(),
                        error = %err,
                        "failed to {verb} a saved credential"
                    );
                    let text = format!("Could not {verb} {}: {err}", saved.describe());
                    table.report(Err(&text));
                }
            }
            table.reload();
        });
    }

    /// Show the last action's outcome, scrolling to it when the table has
    /// pushed it out of view; an empty text clears it.
    fn report(&self, outcome: Result<&str, &str>) {
        let (status, error) = match outcome {
            Ok(text) => (text, ""),
            Err(text) => ("", text),
        };
        for (label, text) in [(&self.status, status), (&self.error, error)] {
            label.set_text(text);
            label.set_visible(!text.is_empty());
            let viewport = label.ancestor(gtk4::Viewport::static_type());
            if let Some(viewport) = viewport.and_downcast::<gtk4::Viewport>()
                && !text.is_empty()
            {
                // It gets its place in the page in the layout after the
                // first tick.
                let placed = std::cell::Cell::new(false);
                // Weak: closing the window stops the ticks, and a callback
                // still waiting must not keep the page.
                let viewport = viewport.downgrade();
                label.add_tick_callback(move |label, _| {
                    if !placed.replace(true) {
                        return glib::ControlFlow::Continue;
                    }
                    if let Some(viewport) = viewport.upgrade() {
                        viewport.scroll_to(label, None);
                    }
                    glib::ControlFlow::Break
                });
            }
        }
    }
}

fn no_answer() -> CredentialError {
    CredentialError::Unavailable("the keyring did not answer".into())
}

fn header_row(kinds: &gtk4::SizeGroup, buttons: &gtk4::SizeGroup) -> gtk4::ListBoxRow {
    let [session, kind, actions] = ["Session", "Type", ""].map(cell);
    for title in [&session, &kind] {
        title.add_css_class("heading");
    }
    session.set_hexpand(true);
    kinds.add_widget(&kind);
    buttons.add_widget(&actions);
    row(&[
        session.upcast_ref(),
        kind.upcast_ref(),
        actions.upcast_ref(),
    ])
}

fn cell(text: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .xalign(0.0)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .width_chars(text.chars().count().min(14) as i32)
        .build()
}

/// Asks for the new secret twice, since it cannot be looked at: neither
/// field has a peek icon. OK waits until both hold the same.
fn change_dialog(parent: Option<&gtk4::Window>, saved: &SavedRow) -> Modal<Zeroizing<Vec<u8>>> {
    let modal = Modal::new("Change saved credential", parent);
    modal.window.set_default_width(420);
    modal.window.set_resizable(false);

    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    set_margins(&content, 12);
    content.append(&wrapped_label(&format!("Replace {}.", saved.describe())));
    if saved.note == Some(SHARED_NOTE) {
        content.append(&dim_label(SHARED_NOTE));
    }
    let grid = gtk4::Grid::builder()
        .row_spacing(6)
        .column_spacing(12)
        .build();
    let [typed, repeated] = [(0, "New:"), (1, "Repeat:")].map(|(line, text)| {
        let entry = gtk4::PasswordEntry::builder()
            .show_peek_icon(false)
            .activates_default(true)
            .hexpand(true)
            .build();
        let label = gtk4::Label::builder()
            .label(text)
            .halign(gtk4::Align::End)
            .mnemonic_widget(&entry)
            .build();
        grid.attach(&label, 0, line, 1, 1);
        grid.attach(&entry, 1, line, 1, 1);
        entry
    });
    content.append(&grid);
    let mismatch = error_label();
    content.append(&mismatch);

    let for_ok = typed.clone();
    content.append(&ok_cancel_row(&modal, move || {
        Some(Zeroizing::new(for_ok.text().as_bytes().to_vec()))
    }));
    if let Some(ok) = modal.window.default_widget() {
        ok.set_sensitive(false);
        for entry in [&typed, &repeated] {
            // Weak: a field that owned itself would outlive the dialog,
            // the typed secret with it.
            entry.connect_changed(glib::clone!(
                #[weak]
                typed,
                #[weak]
                repeated,
                #[weak]
                ok,
                #[weak]
                mismatch,
                move |_| {
                    let (valid, text) = check_typed(&typed.text(), &repeated.text());
                    ok.set_sensitive(valid);
                    mismatch.set_text(text);
                }
            ));
        }
    }
    modal.window.set_child(Some(&content));
    typed.grab_focus();
    modal
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(in crate::ui) mod gtk_tests;
