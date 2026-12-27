//! The bar over an SSH terminal that offers key login after a password
//! sign-in (doc 04 §The offer after a password sign-in).
//!
//! [`Facts::offer`] decides and is display-free. The bar is in the page
//! before the terminal is measured, so the shell starts at its final size.
//! It never takes the keyboard: its buttons cannot be focused, or GTK would
//! focus the first one when the user switches to a tab not shown before.

use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;

use super::terminal::focus_terminal;
use super::{page_store, state};
use crate::store::SessionStore;
use crate::store::model::{AuthMethod, SessionConfig, SessionType};
use crate::ui::translucency::CHROME_CLASS;
use crate::ui::widgets::{data, set_data, window_of};

/// The window action that opens the key setup dialog; its `i64` parameter
/// is the session id. The bar needs it: a window without it shows none.
pub(crate) const KEY_SETUP_ACTION: &str = "key_setup";

/// Settings rows (doc 13 §Settings rows).
pub(crate) const KEY_SETUP_OFFER_SETTING: &str = "key_setup_offer";
pub(crate) const KEY_SETUP_DECLINED_SETTING: &str = "key_setup_declined";

/// Page data key: the bar the page shows, held weakly.
const BAR_KEY: &str = "wayterm-key-offer";

/// The sessions that answered "Not Now"; an unreadable row is none.
pub(crate) fn declined(store: &SessionStore) -> Vec<i64> {
    store
        .setting(KEY_SETUP_DECLINED_SETTING)
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

fn decline(store: &SessionStore, session_id: i64) -> rusqlite::Result<()> {
    let mut ids = declined(store);
    if !ids.contains(&session_id) {
        ids.push(session_id);
    }
    store.set_setting(
        KEY_SETUP_DECLINED_SETTING,
        &serde_json::json!(ids).to_string(),
    )
}

pub(crate) fn clear_declined(store: &SessionStore) -> rusqlite::Result<()> {
    store.set_setting(KEY_SETUP_DECLINED_SETTING, "[]")
}

/// What the offer depends on, read when the connect succeeds.
struct Facts<'a> {
    /// The first connect of a tab the user opened.
    newly_opened: bool,
    /// The session as the tab signed in with it.
    tab: &'a SessionConfig,
    /// Its row as it is now, if it still has one.
    row: Option<&'a SessionConfig>,
    offer_on: bool,
    declined: &'a [i64],
    /// The window has [`KEY_SETUP_ACTION`].
    can_set_up: bool,
}

impl Facts<'_> {
    fn offer(&self) -> bool {
        self.newly_opened
            && self.can_set_up
            && self.offer_on
            && self.tab.id > 0
            && !self.declined.contains(&self.tab.id)
            && signs_in_with_password(self.tab)
            && self.row.is_some_and(signs_in_with_password)
    }
}

fn signs_in_with_password(session: &SessionConfig) -> bool {
    session.session_type == SessionType::SSH
        && matches!(session.auth_method, None | Some(AuthMethod::Password))
}

/// What fills `page` for a session that just signed in: `terminal`, under
/// the bar when the setup is offered.
pub(super) fn terminal_area(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &SessionConfig,
    terminal: &gtk4::Widget,
) -> gtk4::Widget {
    let Some(store) = page_store(page) else {
        return terminal.clone();
    };
    let row = store.get_session(session.id).ok();
    let facts = Facts {
        // Until the transport is up: a try that fails before does not count.
        newly_opened: state(page).newly_opened.get(),
        tab: session,
        row: row.as_ref(),
        offer_on: store.flag(KEY_SETUP_OFFER_SETTING),
        declined: &declined(&store),
        can_set_up: window_of(page)
            .and_downcast::<gtk4::ApplicationWindow>()
            .is_some_and(|window| window.lookup_action(KEY_SETUP_ACTION).is_some()),
    };
    if !facts.offer() {
        return terminal.clone();
    }
    let name = row.as_ref().map_or(&session.name, |row| &row.name);
    let bar = build_bar(notebook, page, session.id, name, &store);
    set_data(page, BAR_KEY, bar.downgrade());
    let area = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    area.append(&bar);
    terminal.set_hexpand(true);
    terminal.set_vexpand(true);
    area.append(terminal);
    area.upcast()
}

/// Take the bar off `page`, if it shows one; the terminal gets its rows.
pub(super) fn hide(page: &gtk4::Widget) {
    let Some(bar) = data::<glib::WeakRef<gtk4::Box>>(page, BAR_KEY).and_then(|bar| bar.upgrade())
    else {
        return;
    };
    if let Some(area) = bar.parent().and_downcast::<gtk4::Box>() {
        area.remove(&bar);
    }
}

fn build_bar(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session_id: i64,
    name: &str,
    store: &Rc<SessionStore>,
) -> gtk4::Box {
    let text = format!("Sign in to “{name}” with a key instead of a password?");
    // The middle goes first, which in a long text is the session's name.
    let label = gtk4::Label::builder()
        .label(&text)
        .tooltip_text(&text)
        .ellipsize(gtk4::pango::EllipsizeMode::Middle)
        .hexpand(true)
        .xalign(0.0)
        .build();
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    line.set_margin_top(4);
    line.set_margin_bottom(4);
    line.set_margin_start(8);
    line.set_margin_end(8);
    line.append(&label);

    line.append(&bar_button("Set Up…", notebook, page, move |page| {
        let action = format!("win.{KEY_SETUP_ACTION}");
        if let Err(err) = page.activate_action(&action, Some(&session_id.to_variant())) {
            tracing::warn!(error = %err, "the key setup did not open");
        }
    }));
    let for_decline = store.clone();
    line.append(&bar_button("Not Now", notebook, page, move |_| {
        warn_unsaved(
            KEY_SETUP_DECLINED_SETTING,
            decline(&for_decline, session_id),
        );
    }));
    let for_off = store.clone();
    line.append(&bar_button(
        "Don't Offer Again",
        notebook,
        page,
        move |_| {
            warn_unsaved(
                KEY_SETUP_OFFER_SETTING,
                for_off.set_setting(KEY_SETUP_OFFER_SETTING, "0"),
            );
        },
    ));

    let bar = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    bar.add_css_class(CHROME_CLASS);
    bar.append(&line);
    bar.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
    bar
}

/// A button that takes the bar away, gives the terminal the focus, then
/// runs `answer`.
fn bar_button(
    label: &str,
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    answer: impl Fn(&gtk4::Widget) + 'static,
) -> gtk4::Button {
    let button = gtk4::Button::builder()
        .label(label)
        // Gives way after the text does, so a narrow tab still shows all three.
        .can_shrink(true)
        .focusable(false)
        .focus_on_click(false)
        .build();
    let (notebook, page) = (notebook.downgrade(), page.downgrade());
    button.connect_clicked(move |_| {
        let (Some(notebook), Some(page)) = (notebook.upgrade(), page.upgrade()) else {
            return;
        };
        hide(&page);
        focus_terminal(&notebook, &page);
        answer(&page);
    });
    button
}

fn warn_unsaved(key: &str, saved: rusqlite::Result<()>) {
    if let Err(err) = saved {
        tracing::warn!(key = %key, error = %err, "failed to save setting");
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(in crate::ui) mod gtk_tests;
