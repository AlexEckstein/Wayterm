//! The first page: which key, how it is protected, and who adds it.

use gtk4::prelude::*;
use zeroize::Zeroizing;

use super::form::{
    Form, KINDS, NO_KEYRING, NO_PASSPHRASE_WARNING, Protect, account_text, existing_text,
};
use super::{page, page_label, titled};
use crate::store::model::SessionConfig;
use crate::transport::keys::{Account, KeyKind};
use crate::ui::dialogs::auth::typed_secret;
use crate::ui::dialogs::key_setup::flow::Found;
use crate::ui::widgets::error_label;

pub(super) struct Choices {
    pub(super) root: gtk4::Box,
    looking: gtk4::Box,
    form: gtk4::Box,
    pub(super) existing: gtk4::CheckButton,
    existing_rows: gtk4::Box,
    existing_detail: gtk4::Label,
    ask: gtk4::Box,
    pub(super) existing_passphrase: gtk4::PasswordEntry,
    pub(super) save_existing: gtk4::CheckButton,
    pub(super) new: gtk4::CheckButton,
    new_rows: gtk4::Box,
    kind: gtk4::DropDown,
    pub(super) generated: gtk4::CheckButton,
    no_keyring: gtk4::Label,
    pub(super) typed: gtk4::CheckButton,
    typed_rows: gtk4::Box,
    pub(super) first: gtk4::PasswordEntry,
    pub(super) second: gtk4::PasswordEntry,
    pub(super) save_typed: gtk4::CheckButton,
    pub(super) unprotected: gtk4::CheckButton,
    pub(super) warning: gtk4::Label,
    pub(super) at_stake: gtk4::Label,
    pub(super) by_hand: gtk4::CheckButton,
    pub(super) error: gtk4::Label,
    pub(super) cancel: gtk4::Button,
    pub(super) go_on: gtk4::Button,
}

fn column(spacing: i32) -> gtk4::Box {
    gtk4::Box::new(gtk4::Orientation::Vertical, spacing)
}

/// Rows that belong to the radio button above them.
fn indented() -> gtk4::Box {
    let rows = column(6);
    rows.set_margin_start(28);
    rows
}

fn passphrase_entry() -> gtk4::PasswordEntry {
    gtk4::PasswordEntry::builder()
        .show_peek_icon(false)
        .activates_default(true)
        .hexpand(true)
        .build()
}

fn save_box() -> gtk4::CheckButton {
    gtk4::CheckButton::with_label("Save the passphrase to the keyring")
}

impl Choices {
    pub(super) fn new(session: &SessionConfig, account: &Account) -> Self {
        let content = column(12);
        content.append(&titled(&format!("Key login for “{}”", session.name)));
        content.append(&page_label(&format!(
            "Sign in to {} with a key of its own. The session changes only after the key \
             has signed in.",
            account_text(account)
        )));

        let looking = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let spinner = gtk4::Spinner::new();
        spinner.start();
        looking.append(&spinner);
        looking.append(&gtk4::Label::new(Some(
            "Looking for a key you already have…",
        )));
        content.append(&looking);

        let form = column(12);
        let existing = gtk4::CheckButton::with_label("Use the key this account already has");
        let existing_detail = page_label("");
        existing_detail.add_css_class("dim-label");
        let existing_passphrase = passphrase_entry();
        let save_existing = save_box();
        let ask = column(6);
        ask.append(&fields(&[(
            "Passphrase of this key:",
            &existing_passphrase,
        )]));
        ask.append(&save_existing);
        let existing_rows = indented();
        existing_rows.append(&existing_detail);
        existing_rows.append(&ask);

        let new = gtk4::CheckButton::with_label("Make a new key");
        new.set_group(Some(&existing));
        let kind = gtk4::DropDown::from_strings(&KINDS.map(|(_, name)| name));
        let kind_label = gtk4::Label::builder()
            .label("Type:")
            .mnemonic_widget(&kind)
            .build();
        let kind_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        kind_row.append(&kind_label);
        kind_row.append(&kind);

        let generated = gtk4::CheckButton::with_label(
            "Protect it with a passphrase that Wayterm makes and saves",
        );
        let no_keyring = page_label(NO_KEYRING);
        no_keyring.add_css_class("dim-label");
        no_keyring.set_margin_start(28);
        let typed = gtk4::CheckButton::with_label("Protect it with a passphrase of your own");
        typed.set_group(Some(&generated));
        let (first, second) = (passphrase_entry(), passphrase_entry());
        let save_typed = save_box();
        let typed_rows = indented();
        typed_rows.append(&fields(&[("Passphrase:", &first), ("Repeat:", &second)]));
        typed_rows.append(&save_typed);
        let unprotected = gtk4::CheckButton::with_label("No passphrase");
        unprotected.set_group(Some(&generated));
        let warning = page_label(NO_PASSPHRASE_WARNING);
        warning.add_css_class("warning");
        warning.set_margin_start(28);
        let at_stake = page_label("");
        at_stake.add_css_class("warning");

        let new_rows = indented();
        for row in [
            kind_row.upcast_ref::<gtk4::Widget>(),
            generated.upcast_ref(),
            no_keyring.upcast_ref(),
            typed.upcast_ref(),
            typed_rows.upcast_ref(),
            unprotected.upcast_ref(),
            warning.upcast_ref(),
        ] {
            new_rows.append(row);
        }

        let by_hand = gtk4::CheckButton::with_label("I'll add the key to the server myself");
        for row in [
            existing.upcast_ref::<gtk4::Widget>(),
            existing_rows.upcast_ref(),
            new.upcast_ref(),
            new_rows.upcast_ref(),
            at_stake.upcast_ref(),
            gtk4::Separator::new(gtk4::Orientation::Horizontal).upcast_ref(),
            by_hand.upcast_ref(),
        ] {
            form.append(row);
        }
        form.set_visible(false);
        content.append(&form);

        let error = error_label();
        error.set_max_width_chars(super::TEXT_WIDTH);
        error.set_visible(false);
        content.append(&error);
        let cancel = gtk4::Button::with_label("Cancel");
        let go_on = gtk4::Button::with_label("Continue");
        go_on.set_sensitive(false);
        let root = page(&content, &[&cancel, &go_on]);

        Self {
            root,
            looking,
            form,
            existing,
            existing_rows,
            existing_detail,
            ask,
            existing_passphrase,
            save_existing,
            new,
            new_rows,
            kind,
            generated,
            no_keyring,
            typed,
            typed_rows,
            first,
            second,
            save_typed,
            unprotected,
            warning,
            at_stake,
            by_hand,
            error,
            cancel,
            go_on,
        }
    }

    /// Call `changed` whenever a control is.
    pub(super) fn connect_changed(&self, changed: impl Fn() + Clone + 'static) {
        for check in [
            &self.existing,
            &self.generated,
            &self.typed,
            &self.unprotected,
            &self.save_typed,
            &self.save_existing,
        ] {
            let changed = changed.clone();
            check.connect_toggled(move |_| changed());
        }
        for entry in self.entries() {
            let changed = changed.clone();
            entry.connect_changed(move |_| changed());
        }
    }

    fn entries(&self) -> [&gtk4::PasswordEntry; 3] {
        [&self.existing_passphrase, &self.first, &self.second]
    }

    pub(super) fn clear_secrets(&self) {
        for entry in self.entries() {
            entry.set_text("");
        }
    }

    /// Start over with what `found` suggests.
    pub(super) fn fill(&self, found: &Found) {
        self.clear_secrets();
        let first = Form::first(found);
        self.existing_detail.set_text(
            &found
                .existing
                .as_ref()
                .map(existing_text)
                .unwrap_or_default(),
        );
        let (existing, new) = (&self.existing, &self.new);
        if first.use_existing { existing } else { new }.set_active(true);
        self.protection(first.protect).set_active(true);
        for save in [&self.save_existing, &self.save_typed] {
            save.set_active(found.keyring);
            save.set_sensitive(found.keyring);
            let why = (!found.keyring).then_some(NO_KEYRING);
            save.set_tooltip_text(why);
        }
        self.generated.set_sensitive(found.keyring);
        self.no_keyring.set_visible(!found.keyring);
        // Without another choice it is just a heading.
        existing.set_visible(found.existing.is_some());
        self.looking.set_visible(false);
        self.form.set_visible(true);
        self.sync(found);
        if first.use_existing { existing } else { new }.grab_focus();
    }

    fn protection(&self, protect: Protect) -> &gtk4::CheckButton {
        match protect {
            Protect::Generated => &self.generated,
            Protect::Typed => &self.typed,
            Protect::None => &self.unprotected,
        }
    }

    /// Show what the choices as they are ask for.
    pub(super) fn sync(&self, found: &Found) {
        let form = self.form();
        let ask = found.existing.as_ref().is_some_and(|existing| existing.ask);
        self.existing_rows.set_visible(form.use_existing);
        self.ask.set_visible(ask);
        self.new_rows.set_visible(!form.use_existing);
        self.typed_rows.set_visible(form.protect == Protect::Typed);
        self.warning.set_visible(form.protect == Protect::None);
        let at_stake = form.at_stake(found);
        self.at_stake.set_visible(at_stake.is_some());
        self.at_stake.set_text(&at_stake.unwrap_or_default());
        let (ready, mismatch) = form.check(found);
        self.go_on.set_sensitive(ready);
        self.fail(mismatch);
    }

    pub(super) fn fail(&self, why: &str) {
        self.error.set_text(why);
        self.error.set_visible(!why.is_empty());
    }

    pub(super) fn form(&self) -> Form {
        let typed = |entry: &gtk4::PasswordEntry| -> Zeroizing<String> {
            typed_secret(entry.upcast_ref::<gtk4::Editable>())
        };
        Form {
            use_existing: self.existing.is_active(),
            existing_passphrase: typed(&self.existing_passphrase),
            save_existing: self.save_existing.is_active(),
            kind: self.kind.selected() as usize,
            protect: if self.typed.is_active() {
                Protect::Typed
            } else if self.unprotected.is_active() {
                Protect::None
            } else {
                Protect::Generated
            },
            typed: typed(&self.first),
            repeated: typed(&self.second),
            save_typed: self.save_typed.is_active(),
            by_hand: self.by_hand.is_active(),
        }
    }

    /// Whether the arithmetic of the chosen key takes seconds.
    pub(super) fn makes_rsa(&self) -> bool {
        let form = self.form();
        !form.use_existing && KINDS[form.kind].0 == KeyKind::Rsa4096
    }
}

/// Labelled entries, one per line.
fn fields(rows: &[(&str, &gtk4::PasswordEntry)]) -> gtk4::Grid {
    let grid = gtk4::Grid::builder()
        .row_spacing(6)
        .column_spacing(12)
        .build();
    for (line, (text, entry)) in rows.iter().enumerate() {
        let label = gtk4::Label::builder()
            .label(*text)
            .halign(gtk4::Align::End)
            .mnemonic_widget(*entry)
            .build();
        entry.update_property(&[gtk4::accessible::Property::Label(text)]);
        grid.attach(&label, 0, line as i32, 1, 1);
        grid.attach(*entry, 1, line as i32, 1, 1);
    }
    grid
}
