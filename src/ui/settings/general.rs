//! The General settings page (doc 13 §General): on/off switches for the
//! settings rows the app acts on, and the terminal backend choice. Every
//! flip is saved at once and applied live.
//!
//! [`TOGGLES`] and the functions over it are display-free; [`page`] only
//! renders them. A missing row reads as on
//! ([`flag_enabled`](crate::store::db::flag_enabled)), so the page shows what
//! the app does even for a row that was never written.
//!
//! "Clear all reminders" turns back on every notice the user silenced with
//! "Do not show me again" ([`REMINDERS`]), and the key login offer for every
//! session that answered it with "Not Now".
//!
//! The "Ghostty terminal" check box writes `default_backend`
//! (`ghostty`/`vte`) for tabs opened afterwards. In a build without
//! the `backend-ghostty` feature it is shown disabled, and VTE is used
//! whatever the row says.

use std::rc::Rc;

use gtk4::prelude::*;

use super::customize;
use crate::store::SessionStore;
use crate::terminal::{
    BackendKind, DEFAULT_BACKEND_SETTING, DEFAULT_COLOR_SCHEME_SETTING,
    GHOSTTY_COLOR_SCHEME_SETTING, GHOSTTY_COMPILED, VTE_COLOR_SCHEME_SETTING,
};
use crate::ui::panels::sftp_sidebar;
use crate::ui::tabs::{self, key_offer, resilience};
use crate::ui::{appearance, status_bar, tray};

// ---------------------------------------------------------------------------
// Display-free data layer
// ---------------------------------------------------------------------------

/// One switch: a settings row and the text beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Toggle {
    pub key: &'static str,
    pub title: &'static str,
    /// What the switch does, and what "off" means.
    pub subtitle: &'static str,
}

/// The switches, in page order.
pub const TOGGLES: [Toggle; 4] = [
    Toggle {
        key: resilience::CONFIRM_CLOSE_SETTING,
        title: "Confirm before closing a connected tab",
        subtitle: "Ask before closing a tab whose connection is live.",
    },
    Toggle {
        key: resilience::RECONNECT_ON_DROP_SETTING,
        title: "Reconnect automatically",
        subtitle: "Retry a dropped connection on its own. Off: ask before each attempt.",
    },
    Toggle {
        key: sftp_sidebar::SFTP_ON_CONNECT_SETTING,
        title: "Open SFTP on connect",
        subtitle: "Switch the side panel to SFTP when an SSH session connects. Off: \
                   no SFTP channel opens until you view that tab's SFTP panel.",
    },
    Toggle {
        key: tray::MINIMIZE_TO_TRAY_KEY,
        title: "Minimize to tray on close",
        subtitle: "Closing the window hides it in the system tray. Without a tray, \
                   closing quits.",
    },
];

/// Every toggle with its stored value, in page order.
pub fn values(store: &SessionStore) -> Vec<(Toggle, bool)> {
    TOGGLES
        .iter()
        .map(|toggle| (*toggle, store.flag(toggle.key)))
        .collect()
}

/// Store one switch as `1`/`0`; [`apply`] makes it take effect.
pub fn save(store: &SessionStore, key: &str, on: bool) -> rusqlite::Result<()> {
    store.set_setting(key, if on { "1" } else { "0" })
}

/// The settings rows behind every "Do not show me again" check box, and the
/// key login offer's "Don't Offer Again"; a new notice adds its row here so
/// "Clear all reminders" covers it.
pub const REMINDERS: [&str; 3] = [
    tabs::TMUX_NOTICE_SETTING,
    resilience::CONFIRM_CLOSE_NOTICE_SETTING,
    key_offer::KEY_SETUP_OFFER_SETTING,
];

pub const CLEAR_REMINDERS_TITLE: &str = "Clear all reminders";
pub const CLEAR_REMINDERS_SUBTITLE: &str = "Show again every notice and offer you turned off.";

/// Whether any reminder is silenced (the Clear button has work to do).
pub fn any_reminder_silenced(store: &SessionStore) -> bool {
    REMINDERS.iter().any(|key| !store.flag(key)) || !key_offer::declined(store).is_empty()
}

/// Turn every reminder back on.
pub fn clear_reminders(store: &SessionStore) -> rusqlite::Result<()> {
    REMINDERS
        .iter()
        .try_for_each(|key| save(store, key, true))?;
    key_offer::clear_declined(store)
}

/// The check box's text.
pub const GHOSTTY_TITLE: &str = "Ghostty terminal";
pub const GHOSTTY_SUBTITLE: &str = "Draw new tabs with libghostty-vt instead of VTE. \
                                    Open tabs keep their terminal.";
/// The tooltip of the disabled check box in a build without the backend.
pub const GHOSTTY_UNAVAILABLE: &str = "rebuild with the backend-ghostty feature to enable";

/// The stored `default_backend`; missing or unreadable is VTE.
pub fn backend(store: &SessionStore) -> BackendKind {
    BackendKind::from_setting(store.setting(DEFAULT_BACKEND_SETTING).as_deref())
}

/// Store the backend for new tabs; [`apply`] makes it take effect.
pub fn save_backend(store: &SessionStore, kind: BackendKind) -> rusqlite::Result<()> {
    store.set_setting(DEFAULT_BACKEND_SETTING, kind.as_setting())
}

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

// ---------------------------------------------------------------------------
// GTK layer
// ---------------------------------------------------------------------------

/// The page widget: a heading over one row per toggle and the reminders
/// reset, then the terminal backend.
pub fn page(store: Rc<SessionStore>) -> gtk4::Widget {
    let behavior = super::boxed_list();
    for (toggle, on) in values(&store) {
        behavior.append(&toggle_row(toggle, on, &store));
    }
    behavior.append(&clear_reminders_row(&store));
    let terminal_heading = super::heading("Terminal");
    terminal_heading.set_margin_top(12);
    let terminal = super::boxed_list();
    terminal.append(&backend_row(&store));
    super::scrolling_page(&[
        super::heading("Behavior").upcast_ref(),
        behavior.upcast_ref(),
        terminal_heading.upcast_ref(),
        terminal.upcast_ref(),
    ])
}

/// title over subtitle | switch.
fn toggle_row(toggle: Toggle, on: bool, store: &Rc<SessionStore>) -> gtk4::ListBoxRow {
    let switch = gtk4::Switch::builder()
        .active(on)
        .valign(gtk4::Align::Center)
        .build();
    let text = super::described(toggle.title, Some(toggle.subtitle), &switch);
    let store = Rc::clone(store);
    switch.connect_active_notify(move |switch| {
        if let Err(err) = save(&store, toggle.key, switch.is_active()) {
            tracing::warn!(key = %toggle.key, error = %err, "failed to save setting");
            return;
        }
        apply(&store);
    });
    super::row(&[text.upcast_ref(), switch.upcast_ref()])
}

/// title over subtitle | Clear. Insensitive while no reminder is silenced.
fn clear_reminders_row(store: &Rc<SessionStore>) -> gtk4::ListBoxRow {
    let button = gtk4::Button::builder()
        .label("Clear")
        .valign(gtk4::Align::Center)
        .sensitive(any_reminder_silenced(store))
        .build();
    let text = super::described(
        CLEAR_REMINDERS_TITLE,
        Some(CLEAR_REMINDERS_SUBTITLE),
        &button,
    );
    follow_reminders(&button, store);
    let store = Rc::clone(store);
    button.connect_clicked(move |button| {
        if let Err(err) = clear_reminders(&store) {
            tracing::warn!(error = %err, "failed to clear reminders");
            return;
        }
        button.set_sensitive(false);
    });
    super::row(&[text.upcast_ref(), button.upcast_ref()])
}

/// Look up again whether `button` has work to do each time it may be seen
/// anew: a notice is silenced in the main window, which this one does not
/// block.
fn follow_reminders(button: &gtk4::Button, store: &Rc<SessionStore>) {
    let store = Rc::clone(store);
    let look = Rc::new(move |button: &gtk4::Button| {
        button.set_sensitive(any_reminder_silenced(&store));
    });
    // Back to this page.
    let for_map = Rc::clone(&look);
    button.connect_map(move |button| for_map(button));
    // Back to this window, which kept the page on screen.
    button.connect_realize(move |button| {
        let Some(window) = button.root().and_downcast::<gtk4::Window>() else {
            return;
        };
        let (button, look) = (button.downgrade(), Rc::clone(&look));
        window.connect_is_active_notify(move |window| {
            if window.is_active()
                && let Some(button) = button.upgrade()
            {
                look(&button);
            }
        });
    });
}

/// check box | title over subtitle. Disabled, with a tooltip, in a build
/// without the backend; then it shows VTE, the backend actually used.
fn backend_row(store: &Rc<SessionStore>) -> gtk4::ListBoxRow {
    let check = gtk4::CheckButton::builder()
        .active(backend(store).effective() == BackendKind::Ghostty)
        .valign(gtk4::Align::Center)
        .sensitive(GHOSTTY_COMPILED)
        .build();
    let text = super::described(GHOSTTY_TITLE, Some(GHOSTTY_SUBTITLE), &check);
    let store = Rc::clone(store);
    check.connect_toggled(move |check| {
        let kind = if check.is_active() {
            BackendKind::Ghostty
        } else {
            BackendKind::Vte
        };
        if let Err(err) = save_backend(&store, kind) {
            tracing::warn!(key = %DEFAULT_BACKEND_SETTING, error = %err, "failed to save setting");
            return;
        }
        apply(&store);
    });
    let row = super::row(&[check.upcast_ref(), text.upcast_ref()]);
    if !GHOSTTY_COMPILED && let Some(line) = row.child() {
        line.set_tooltip_text(Some(GHOSTTY_UNAVAILABLE));
    }
    row
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests {
    use super::*;
    use crate::ui::gtk_tests::FatalWarnings;
    use crate::ui::settings::gtk_tests::{descendants, freed_with_its_window, wait_for};

    pub(in crate::ui) fn closing_the_window_frees_the_page() {
        let _fatal = FatalWarnings::new();
        let store = Rc::new(SessionStore::in_memory().unwrap());
        freed_with_its_window(page(Rc::clone(&store)));
        assert_eq!(Rc::strong_count(&store), 1, "the store is still held");
    }

    /// Put the X focus on `window`, as a window manager does when it is
    /// picked; the display these tests run on has none.
    fn focus(window: &gtk4::Window) {
        use x11rb::protocol::xproto::{ConnectionExt, InputFocus};
        let surface = window.surface().unwrap();
        let surface = surface.downcast::<gdk4_x11::X11Surface>().unwrap();
        let xid = u32::try_from(surface.xid()).unwrap();
        // The map has to reach the server before another client's request.
        gtk4::prelude::WidgetExt::display(window).sync();
        let (conn, _) = x11rb::connect(None).expect("x11rb connect under xvfb");
        conn.set_input_focus(InputFocus::PARENT, xid, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        wait_for(|| window.is_active());
    }

    /// A notice silenced while the window is open enables Clear once the
    /// window has the focus again, or the page is back in view.
    pub(in crate::ui) fn clear_reminders_follows_the_rows() {
        let _fatal = FatalWarnings::new();
        let store = Rc::new(SessionStore::in_memory().unwrap());
        let page = page(Rc::clone(&store));
        let mut buttons: Vec<gtk4::Button> = Vec::new();
        descendants(&page, &mut buttons);
        let clear = buttons
            .into_iter()
            .find(|button| button.label().as_deref() == Some("Clear"))
            .unwrap();
        let window = gtk4::Window::builder().child(&page).build();
        window.present();
        focus(&window);
        assert!(!clear.is_sensitive(), "nothing is silenced yet");

        // The focus moves to another window, a notice is silenced there.
        let other = gtk4::Window::new();
        other.present();
        focus(&other);
        wait_for(|| !window.is_active());
        save(&store, resilience::CONFIRM_CLOSE_NOTICE_SETTING, false).unwrap();
        focus(&window);
        assert!(clear.is_sensitive(), "still greyed with the focus back");

        clear.emit_clicked();
        assert!(!clear.is_sensitive());

        // Away from the page and back, as a switch in the sidebar does.
        page.set_visible(false);
        save(&store, tabs::TMUX_NOTICE_SETTING, false).unwrap();
        page.set_visible(true);
        assert!(clear.is_sensitive(), "still greyed back in view");

        other.destroy();
        window.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::backend_preference;

    /// Clearing turns every silenced reminder back on.
    #[test]
    fn clearing_reminders_turns_them_all_back_on() {
        let store = SessionStore::in_memory().unwrap();
        assert!(
            !any_reminder_silenced(&store),
            "a fresh store shows them all"
        );

        for key in REMINDERS {
            save(&store, key, false).unwrap();
        }
        assert!(any_reminder_silenced(&store));

        clear_reminders(&store).unwrap();
        assert!(!any_reminder_silenced(&store));
        assert!(REMINDERS.iter().all(|key| store.flag(key)));

        store
            .set_setting(key_offer::KEY_SETUP_DECLINED_SETTING, "[7]")
            .unwrap();
        assert!(any_reminder_silenced(&store), "one session said Not Now");
        clear_reminders(&store).unwrap();
        assert!(!any_reminder_silenced(&store));
        assert!(key_offer::declined(&store).is_empty());
    }

    /// The seeded row reads as VTE; a saved choice round-trips and `apply`
    /// installs it for `create_terminal`.
    #[test]
    fn backend_choice_round_trips_and_applies() {
        // `apply` also installs the reconnect settings.
        let _guard = resilience::tests::take_turn();
        let store = SessionStore::in_memory().unwrap();
        assert_eq!(backend(&store), BackendKind::Vte);

        save_backend(&store, BackendKind::Ghostty).unwrap();
        assert_eq!(
            store
                .get_setting(DEFAULT_BACKEND_SETTING)
                .unwrap()
                .as_deref(),
            Some("ghostty")
        );
        assert_eq!(backend(&store), BackendKind::Ghostty);
        apply(&store);
        assert_eq!(backend_preference(), BackendKind::Ghostty);

        save_backend(&store, BackendKind::Vte).unwrap();
        apply(&store);
        assert_eq!(backend_preference(), BackendKind::Vte);
    }
}
