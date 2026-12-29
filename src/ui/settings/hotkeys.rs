//! The Keyboard Shortcuts settings page (doc 11 §Settings page): every action
//! with its binding, a Capture button that records the next chord, and Reset.
//!
//! [`SettingsView`] is the display-free logic (rows, capture formatting,
//! conflicts, rebind-then-save); the GTK functions only render it. A
//! captured chord that is taken raises "… is already bound to 'X'.
//! Override?"; overriding unbinds the loser. Every change is saved at once.
//! A `ListBox` stands in for a `ColumnView`: same columns, far less
//! machinery for a fixed 34-row table.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gdk, glib};
use thiserror::Error;

use crate::hotkeys::{
    Action, ActionContext, ConflictPolicy, HotkeyEngine, KeyChord, RebindError, ui_key_is_bindable,
};
use crate::store::SessionStore;
use crate::ui::widgets::{confirm, set_margins, window_of};

// ---------------------------------------------------------------------------
// Display-free data layer
// ---------------------------------------------------------------------------

/// Why a rebind or reset through the UI failed.
#[derive(Debug, Error)]
pub enum SettingsError {
    #[error(transparent)]
    Rebind(#[from] RebindError),
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
}

/// One list row: name | key | context, plus reset state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsRow {
    pub id: String,
    pub display_name: String,
    pub current_key: String,
    pub default_key: String,
    pub context: ActionContext,
    pub context_label: String,
    pub is_default: bool,
    pub enabled: bool,
}

impl SettingsRow {
    pub fn from_action(action: &Action) -> Self {
        Self {
            id: action.id.clone(),
            display_name: action.display_name.clone(),
            current_key: action.current_key.clone(),
            default_key: action.default_key.clone(),
            context: action.context,
            context_label: context_label(action.context).to_string(),
            is_default: action.is_default,
            enabled: action.enabled,
        }
    }
}

/// The context column's text.
pub fn context_label(context: ActionContext) -> &'static str {
    match context {
        ActionContext::Global => "Global",
        ActionContext::Terminal => "Terminal",
        ActionContext::SessionTree => "Session Tree",
        ActionContext::Sftp => "SFTP",
        ActionContext::RdpTab => "RDP Tab",
        ActionContext::VncTab => "VNC Tab",
    }
}

/// The settings logic; every function takes what it works on.
pub struct SettingsView;

impl SettingsView {
    /// Every action as a row, in table order.
    pub fn rows(engine: &HotkeyEngine) -> Vec<SettingsRow> {
        Self::rows_from_registry(engine.registry())
    }

    pub fn rows_from_registry(registry: &crate::hotkeys::ActionRegistry) -> Vec<SettingsRow> {
        registry
            .ordered_actions()
            .into_iter()
            .map(SettingsRow::from_action)
            .collect()
    }

    /// A captured chord in UI format; `None` if GDK cannot name the key.
    pub fn capture_label(chord: KeyChord) -> Option<String> {
        chord.to_ui_key()
    }

    /// The chord to bind for a captured one, or why it cannot be bound.
    pub fn chord_to_bind(chord: KeyChord) -> Result<String, String> {
        match Self::capture_label(chord) {
            Some(key) if ui_key_is_bindable(&key) => Ok(key),
            Some(key) => Err(format!("{key} cannot be used as a shortcut.")),
            None => Err("That key cannot be used as a shortcut.".to_string()),
        }
    }

    /// Escape cancels capture.
    pub fn is_cancel_key(key: gdk::Key) -> bool {
        key == gdk::Key::Escape
    }

    /// A bare modifier, lock, level or layout switch, or Compose key:
    /// capture keeps waiting for the chord.
    pub fn is_modifier_only(key: gdk::Key) -> bool {
        matches!(
            key,
            gdk::Key::Shift_L
                | gdk::Key::Shift_R
                | gdk::Key::Control_L
                | gdk::Key::Control_R
                | gdk::Key::Alt_L
                | gdk::Key::Alt_R
                | gdk::Key::Super_L
                | gdk::Key::Super_R
                | gdk::Key::Meta_L
                | gdk::Key::Meta_R
                | gdk::Key::Hyper_L
                | gdk::Key::Hyper_R
                | gdk::Key::Caps_Lock
                | gdk::Key::Num_Lock
                | gdk::Key::ISO_Level3_Shift
                | gdk::Key::ISO_Level5_Shift
                | gdk::Key::Mode_switch
                | gdk::Key::ISO_Next_Group
                | gdk::Key::ISO_Prev_Group
                | gdk::Key::Multi_key
        )
    }

    /// The actions an override of `new_key` would unbind.
    pub fn conflicts(engine: &HotkeyEngine, action_id: &str, new_key: &str) -> Vec<SettingsRow> {
        engine
            .conflicts_for(action_id, new_key)
            .into_iter()
            .map(SettingsRow::from_action)
            .collect()
    }

    /// "Ctrl+Shift+T is already bound to 'New Tab'. Override?"
    pub fn override_prompt(new_key: &str, losers: &[SettingsRow]) -> String {
        if losers.is_empty() {
            return format!("{new_key} is not bound to any other action.");
        }
        let names: Vec<String> = losers
            .iter()
            .map(|loser| format!("'{}'", loser.display_name))
            .collect();
        format!(
            "{new_key} is already bound to {}. Override?",
            names.join(", ")
        )
    }

    /// Rebind under `policy` and save; returns the displaced ids. Nothing
    /// is saved if the rebind fails.
    pub fn apply_rebind(
        engine: &mut HotkeyEngine,
        store: &SessionStore,
        action_id: &str,
        new_key: &str,
        policy: ConflictPolicy,
    ) -> Result<Vec<String>, SettingsError> {
        let displaced = engine.rebind_with(action_id, new_key, policy)?;
        engine.save_to_db(store)?;
        Ok(displaced)
    }

    /// Reset to the compiled-in binding under `policy` and save; returns
    /// the displaced ids. Nothing is saved if the reset fails.
    pub fn reset_action(
        engine: &mut HotkeyEngine,
        store: &SessionStore,
        action_id: &str,
        policy: ConflictPolicy,
    ) -> Result<Vec<String>, SettingsError> {
        let displaced = engine.reset_to_default_with(action_id, policy)?;
        engine.save_to_db(store)?;
        Ok(displaced)
    }
}

// ---------------------------------------------------------------------------
// GTK layer
// ---------------------------------------------------------------------------

/// What every settings callback needs.
struct SettingsState {
    engine: Rc<RefCell<HotkeyEngine>>,
    store: Rc<SessionStore>,
}

/// The page widget: a hint above the scrolling action list.
pub fn page(engine: Rc<RefCell<HotkeyEngine>>, store: Rc<SessionStore>) -> gtk4::Widget {
    let state = Rc::new(SettingsState { engine, store });

    let list_box = gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .build();
    refresh_list(&list_box, &state);

    let scrolled = gtk4::ScrolledWindow::builder()
        .child(&list_box)
        .vexpand(true)
        .hexpand(true)
        .build();
    scrolled.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);

    let hint = gtk4::Label::new(Some(
        "Choose \"Capture\" and press the new shortcut. Esc cancels. \
         Rebinding a shortcut already in use asks before overriding it.",
    ));
    hint.set_wrap(true);
    set_margins(&hint, 6);

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    root.append(&hint);
    root.append(&scrolled);
    root.upcast()
}

/// Rebuild the rows from the engine.
fn refresh_list(list_box: &gtk4::ListBox, state: &Rc<SettingsState>) {
    while let Some(child) = list_box.first_child() {
        list_box.remove(&child);
    }
    for row in SettingsView::rows(&state.engine.borrow()) {
        list_box.append(&build_row(row, list_box, state));
    }
}

/// name | key | context | Capture | Reset.
fn build_row(
    row: SettingsRow,
    list_box: &gtk4::ListBox,
    state: &Rc<SettingsState>,
) -> gtk4::ListBoxRow {
    let name = gtk4::Label::new(Some(&row.display_name));
    name.set_xalign(0.0);
    name.set_hexpand(true);

    let key_text = if row.current_key.is_empty() {
        "(unbound)".to_string()
    } else {
        row.current_key.clone()
    };
    let key = gtk4::Label::new(Some(&key_text));
    key.set_xalign(0.0);
    key.set_width_chars(18);

    let context = gtk4::Label::new(Some(&row.context_label));
    context.set_xalign(0.0);
    context.set_width_chars(12);

    let capture_button = gtk4::Button::with_label("Capture");
    {
        let action_id = row.id.clone();
        let display_name = row.display_name.clone();
        // Weak: the button sits in the list its handler works on.
        let list_box = list_box.downgrade();
        let state = Rc::clone(state);
        capture_button.connect_clicked(move |_| {
            if let Some(list_box) = list_box.upgrade() {
                open_capture_dialog(&action_id, &display_name, &list_box, &state);
            }
        });
    }

    let reset_button = gtk4::Button::with_label("Reset");
    reset_button.set_sensitive(!row.is_default);
    reset_button.set_tooltip_text(Some("Reset to default"));
    {
        let action_id = row.id.clone();
        let default_key = row.default_key.clone();
        let list_box = list_box.downgrade();
        let state = Rc::clone(state);
        reset_button.connect_clicked(move |_| {
            let Some(list_box) = list_box.upgrade() else {
                return;
            };
            let reset_id = action_id.clone();
            apply_asking(
                &action_id,
                &default_key,
                &list_box,
                &state,
                move |engine, store, policy| {
                    SettingsView::reset_action(engine, store, &reset_id, policy)
                },
            );
        });
    }

    let hbox = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    hbox.set_margin_top(4);
    hbox.set_margin_bottom(4);
    hbox.set_margin_start(12);
    hbox.set_margin_end(12);
    hbox.append(&name);
    hbox.append(&key);
    hbox.append(&context);
    hbox.append(&capture_button);
    hbox.append(&reset_button);

    gtk4::ListBoxRow::builder().child(&hbox).build()
}

/// The modal "press the new shortcut" window.
fn open_capture_dialog(
    action_id: &str,
    display_name: &str,
    list_box: &gtk4::ListBox,
    state: &Rc<SettingsState>,
) {
    let dialog = gtk4::Window::builder()
        .title("Capture Key")
        .default_width(360)
        .default_height(120)
        .modal(true)
        .build();
    if let Some(parent) = list_box
        .root()
        .and_then(|root| root.downcast::<gtk4::Window>().ok())
    {
        dialog.set_transient_for(Some(&parent));
        dialog.set_destroy_with_parent(true);
    }

    let prompt = gtk4::Label::new(Some(&format!(
        "Press the new shortcut for '{display_name}'.\nEsc cancels."
    )));
    prompt.set_wrap(true);
    set_margins(&prompt, 18);
    dialog.set_child(Some(&prompt));

    let key_controller = gtk4::EventControllerKey::new();
    key_controller.set_propagation_phase(gtk4::PropagationPhase::Capture);
    {
        // Weak: the dialog holds this handler, and the list must not
        // outlive its window.
        let dialog = dialog.downgrade();
        let action_id = action_id.to_string();
        let list_box = list_box.downgrade();
        let state = Rc::clone(state);
        key_controller.connect_key_pressed(move |controller, key, _keycode, modifier_state| {
            let (Some(dialog), Some(list_box)) = (dialog.upgrade(), list_box.upgrade()) else {
                return glib::Propagation::Proceed;
            };
            if SettingsView::is_cancel_key(key) {
                dialog.close();
                return glib::Propagation::Stop;
            }
            // The event knows what the layout makes a modifier, so a key
            // nobody listed is caught too.
            let layout_modifier = controller
                .current_event()
                .and_then(|event| event.downcast::<gdk::KeyEvent>().ok())
                .is_some_and(|event| event.is_modifier());
            if layout_modifier || SettingsView::is_modifier_only(key) {
                // Still waiting for the non-modifier half of the chord.
                return glib::Propagation::Stop;
            }
            match SettingsView::chord_to_bind(KeyChord::new(key, modifier_state)) {
                Ok(new_key) => {
                    dialog.close();
                    handle_captured_key(&action_id, &new_key, &list_box, &state);
                }
                // The window stays, for another chord or Escape.
                Err(why) => prompt.set_text(&format!("{why}\nPress another one. Esc cancels.")),
            }
            glib::Propagation::Stop
        });
    }
    dialog.add_controller(key_controller);
    dialog.present();
}

/// Rebind to a captured chord, asking first if it is taken.
fn handle_captured_key(
    action_id: &str,
    new_key: &str,
    list_box: &gtk4::ListBox,
    state: &Rc<SettingsState>,
) {
    let (id, key) = (action_id.to_string(), new_key.to_string());
    apply_asking(
        action_id,
        new_key,
        list_box,
        state,
        move |engine, store, policy| SettingsView::apply_rebind(engine, store, &id, &key, policy),
    );
}

/// Give `action_id` the chord `new_key` through `apply` (a captured one, or
/// its default on Reset), asking "Override?" first if it is taken.
fn apply_asking(
    action_id: &str,
    new_key: &str,
    list_box: &gtk4::ListBox,
    state: &Rc<SettingsState>,
    apply: impl FnOnce(
        &mut HotkeyEngine,
        &SessionStore,
        ConflictPolicy,
    ) -> Result<Vec<String>, SettingsError>
    + 'static,
) {
    let losers = SettingsView::conflicts(&state.engine.borrow(), action_id, new_key);
    let parent = window_of(list_box);
    let prompt = SettingsView::override_prompt(new_key, &losers);

    let (action_id, new_key) = (action_id.to_string(), new_key.to_string());
    let (list_box, state) = (list_box.clone(), Rc::clone(state));
    let run = move |policy| {
        // Bound first: a `match` on the call would hold the engine
        // borrowed through its arms, and the refresh reads it.
        let result = apply(&mut state.engine.borrow_mut(), &state.store, policy);
        // Also after a failure: a chord that could not be saved is in
        // effect all the same.
        refresh_list(&list_box, &state);
        if let Err(err) = result {
            tracing::warn!(
                action = %action_id,
                chord = %new_key,
                error = %err,
                "failed to change a hotkey"
            );
            report_failure(window_of(&list_box).as_ref(), &err);
        }
    };
    if losers.is_empty() {
        run(ConflictPolicy::Reject);
        return;
    }
    confirm(
        parent.as_ref(),
        &prompt,
        "The other action will be left without a shortcut.",
        "Override",
        move || run(ConflictPolicy::Override),
    );
}

/// Tell the user that a change did not go through.
fn report_failure(parent: Option<&gtk4::Window>, err: &SettingsError) {
    let (message, detail) = match err {
        SettingsError::Db(err) => (
            "The shortcut could not be saved",
            format!("It is in effect now, but may be gone after a restart: {err}"),
        ),
        SettingsError::Rebind(err) => ("The shortcut could not be changed", err.to_string()),
    };
    gtk4::AlertDialog::builder()
        .message(message)
        .detail(detail)
        .modal(true)
        .build()
        .show(parent);
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests {
    use gtk4::glib::translate::IntoGlib;

    use super::*;
    use crate::ui::gtk_tests::FatalWarnings;
    use crate::ui::settings::gtk_tests::{descendants, wait_for};

    /// The page in a window, over a fresh engine.
    struct Shown {
        window: gtk4::Window,
        engine: Rc<RefCell<HotkeyEngine>>,
        store: Rc<SessionStore>,
    }

    impl Shown {
        fn new(store: SessionStore) -> Self {
            let engine = Rc::new(RefCell::new(HotkeyEngine::new()));
            let store = Rc::new(store);
            let window = gtk4::Window::new();
            window.set_child(Some(&page(engine.clone(), store.clone())));
            window.present();
            Self {
                window,
                engine,
                store,
            }
        }

        /// The row of the action called `name`.
        fn row(&self, name: &str) -> gtk4::ListBoxRow {
            let mut rows: Vec<gtk4::ListBoxRow> = Vec::new();
            descendants(self.window.upcast_ref(), &mut rows);
            rows.into_iter()
                .find(|row| labels(row.upcast_ref()).first().map(String::as_str) == Some(name))
                .unwrap_or_else(|| panic!("no row for {name}"))
        }

        /// The key column of `name`'s row.
        fn key_text(&self, name: &str) -> String {
            labels(self.row(name).upcast_ref())[1].clone()
        }

        fn click(&self, name: &str, button: &str) {
            click(self.row(name).upcast_ref(), button);
        }

        /// The dialog open over the window.
        fn dialog(&self) -> gtk4::Window {
            let find = || {
                gtk4::Window::list_toplevels()
                    .into_iter()
                    .filter_map(|toplevel| toplevel.downcast::<gtk4::Window>().ok())
                    .find(|toplevel| {
                        toplevel.is_visible()
                            && toplevel.transient_for().as_ref() == Some(&self.window)
                    })
            };
            wait_for(|| find().is_some());
            find().unwrap()
        }

        /// Press "Capture" on `name`'s row, then the chord.
        fn capture(&self, name: &str, key: gdk::Key, modifiers: gdk::ModifierType) {
            self.click(name, "Capture");
            press(&self.dialog(), key, modifiers);
        }
    }

    fn labels(widget: &gtk4::Widget) -> Vec<String> {
        let mut found: Vec<gtk4::Label> = Vec::new();
        descendants(widget, &mut found);
        found.iter().map(|label| label.text().to_string()).collect()
    }

    fn click(widget: &gtk4::Widget, label: &str) {
        let mut buttons: Vec<gtk4::Button> = Vec::new();
        descendants(widget, &mut buttons);
        buttons
            .iter()
            .find(|button| button.label().as_deref() == Some(label))
            .unwrap_or_else(|| panic!("no button {label}"))
            .emit_clicked();
    }

    /// Give a key press to the handlers on `window` until one takes it.
    fn press(window: &gtk4::Window, key: gdk::Key, modifiers: gdk::ModifierType) {
        press_keyval(window, key.into_glib(), modifiers);
    }

    fn press_keyval(window: &gtk4::Window, keyval: u32, modifiers: gdk::ModifierType) {
        let taken = window
            .observe_controllers()
            .iter::<glib::Object>()
            .flatten()
            .filter_map(|c| c.downcast::<gtk4::EventControllerKey>().ok())
            .any(|handler| handler.emit_by_name("key-pressed", &[&keyval, &0_u32, &modifiers]));
        assert!(taken, "nothing took keyval {keyval:#x}");
    }

    fn ctrl_shift() -> gdk::ModifierType {
        gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
    }

    /// Answering "Override" moves the chord and leaves the loser without
    /// one, in the list and in the store.
    pub(in crate::ui) fn override_moves_the_chord_to_the_captured_action() {
        let _fatal = FatalWarnings::new();
        let shown = Shown::new(SessionStore::in_memory().unwrap());

        shown.capture("Copy Selection", gdk::Key::V, ctrl_shift());
        click(shown.dialog().upcast_ref(), "Override");

        wait_for(|| shown.key_text("Paste") == "(unbound)");
        assert_eq!(shown.key_text("Copy Selection"), "Ctrl+Shift+V");
        assert!(!shown.engine.borrow().action("paste").unwrap().enabled);
        assert_eq!(shown.store.load_custom_hotkeys().unwrap().len(), 2);
        shown.window.destroy();
    }

    /// Reset asks before it takes back a default another action holds.
    pub(in crate::ui) fn reset_asks_before_taking_a_default_back() {
        let _fatal = FatalWarnings::new();
        let shown = Shown::new(SessionStore::in_memory().unwrap());
        shown.capture("Copy Selection", gdk::Key::T, ctrl_shift());
        click(shown.dialog().upcast_ref(), "Override");
        wait_for(|| shown.key_text("New Tab") == "(unbound)");

        shown.click("New Tab", "Reset");
        let question = "Ctrl+Shift+T is already bound to 'Copy Selection'. Override?";
        let dialog = shown.dialog();
        assert!(labels(dialog.upcast_ref()).iter().any(|t| t == question));
        assert_eq!(shown.key_text("New Tab"), "(unbound)", "not yet");

        click(dialog.upcast_ref(), "Override");
        wait_for(|| shown.key_text("New Tab") == "Ctrl+Shift+T");
        assert_eq!(shown.key_text("Copy Selection"), "(unbound)");
        shown.window.destroy();
    }

    /// Closing the window frees the page: no handler holds on to the list,
    /// also not one of a capture window that has come and gone.
    pub(in crate::ui) fn closing_the_window_frees_the_page() {
        let _fatal = FatalWarnings::new();
        let shown = Shown::new(SessionStore::in_memory().unwrap());
        let mut lists: Vec<gtk4::ListBox> = Vec::new();
        descendants(shown.window.upcast_ref(), &mut lists);
        let list = lists.remove(0).downgrade();
        shown.click("Copy Selection", "Capture");
        press(
            &shown.dialog(),
            gdk::Key::Escape,
            gdk::ModifierType::empty(),
        );

        shown.window.destroy();
        drop(shown);
        wait_for(|| list.upgrade().is_none());
    }

    /// A key that cannot be bound is refused in the capture window, which
    /// says why and waits for another one.
    pub(in crate::ui) fn capture_says_why_a_key_cannot_be_used() {
        let _fatal = FatalWarnings::new();
        let shown = Shown::new(SessionStore::in_memory().unwrap());
        shown.click("Copy Selection", "Capture");
        let dialog = shown.dialog();

        // The keysym of a character, which GDK names "U+263A"; and none.
        for (keyval, refusal) in [
            (0x0100_263A, "U+263A cannot be used as a shortcut."),
            (0, "That key cannot be used as a shortcut."),
        ] {
            press_keyval(&dialog, keyval, gdk::ModifierType::empty());
            assert!(dialog.is_visible(), "still waiting");
            let said = labels(dialog.upcast_ref()).join(" ");
            assert!(said.starts_with(refusal), "{said}");
        }

        press(&dialog, gdk::Key::F9, ctrl_shift());
        wait_for(|| shown.key_text("Copy Selection") == "Ctrl+Shift+F9");
        assert!(!dialog.is_visible());
        shown.window.destroy();
    }

    /// A chord that cannot be saved is reported; the list shows it, as it
    /// is in effect all the same.
    pub(in crate::ui) fn a_failed_save_is_reported() {
        let _fatal = FatalWarnings::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let shown = Shown::new(SessionStore::open(&path).unwrap());
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE INSERT ON hotkeys \
                 BEGIN SELECT RAISE(ABORT, 'no room left'); END;",
            )
            .unwrap();

        shown.capture("Copy Selection", gdk::Key::F9, ctrl_shift());

        let alert = shown.dialog();
        let said = labels(alert.upcast_ref()).join(" ");
        assert!(said.contains("The shortcut could not be saved"), "{said}");
        assert!(said.contains("no room left"), "{said}");
        assert_eq!(shown.key_text("Copy Selection"), "Ctrl+Shift+F9");
        alert.destroy();
        shown.window.destroy();
    }

    /// A key the layout makes a modifier, though capture's list does not
    /// name it: its key event says so, and capture keeps waiting.
    pub(in crate::ui) fn capture_waits_past_a_modifier_of_the_layout() {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{
            ConnectionExt, InputFocus, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MappingStatus,
        };
        use x11rb::protocol::xtest::ConnectionExt as _;

        let _fatal = FatalWarnings::new();
        let (conn, screen) = x11rb::connect(None).expect("x11rb connect under xvfb");
        let root = conn.setup().roots[screen].root;
        let (first, last) = (conn.setup().min_keycode, conn.setup().max_keycode);
        let mapping = conn.get_keyboard_mapping(first, last - first + 1);
        let mapping = mapping.unwrap().reply().unwrap();
        let width = mapping.keysyms_per_keycode;
        let mut spare = mapping
            .keysyms
            .chunks(usize::from(width))
            .zip(first..=last)
            .filter(|(syms, _)| syms.iter().all(|sym| *sym == 0))
            .map(|(_, code)| code);
        let (modifier, plain) = (spare.next().unwrap(), spare.next().unwrap());
        let map = |code, keysym| {
            let mut syms = vec![0; usize::from(width)];
            syms[0] = keysym;
            let cookie = conn.change_keyboard_mapping(1, code, width, &syms);
            cookie.unwrap().check().unwrap();
        };
        let set_modifiers = |codes: &[u8]| {
            let cookie = conn.set_modifier_mapping(codes).unwrap();
            assert_eq!(cookie.reply().unwrap().status, MappingStatus::SUCCESS);
        };
        // F13 goes into Mod3, the sixth of the eight modifiers; F14 stays
        // an ordinary key.
        map(modifier, gdk::Key::F13.into_glib());
        map(plain, gdk::Key::F14.into_glib());
        let before = conn.get_modifier_mapping().unwrap().reply().unwrap();
        let mut codes = before.keycodes.clone();
        let each = codes.len() / 8;
        let free = codes[5 * each..6 * each]
            .iter_mut()
            .find(|code| **code == 0);
        *free.expect("room in Mod3") = modifier;
        set_modifiers(&codes);
        // Until GTK has seen what our requests did.
        let display = gdk::Display::default().unwrap();
        let settle = || {
            conn.get_input_focus().unwrap().reply().unwrap();
            display.sync();
            while glib::MainContext::default().iteration(false) {}
        };

        let shown = Shown::new(SessionStore::in_memory().unwrap());
        shown.click("Copy Selection", "Capture");
        let dialog = shown.dialog();
        settle();
        let surface = dialog.surface().unwrap();
        let surface = surface.downcast::<gdk4_x11::X11Surface>().unwrap();
        let window = u32::try_from(surface.xid()).unwrap();
        conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        for code in [modifier, plain] {
            for kind in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
                let fake = conn.xtest_fake_input(kind, code, 0, root, 0, 0, 0);
                fake.unwrap().check().unwrap();
            }
        }
        wait_for(|| !dialog.is_visible());
        assert_eq!(shown.key_text("Copy Selection"), "F14");

        set_modifiers(&before.keycodes);
        map(modifier, 0);
        map(plain, 0);
        settle();
        shown.window.destroy();
    }
}
