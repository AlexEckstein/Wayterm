//! The side dock's Macros panel (doc 12 §Panel): the saved macros with
//! Play, Edit and Delete, and Record. Recording and playback act on the
//! notebook's current tab, which needs a connected terminal; a recording
//! stays on the tab it started in.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;

use crate::macros::{InputTap, Macro, MacroStep, Playback, PlaybackEnd};
use crate::store::SessionStore;
use crate::ui::panels::macro_editor::{MacroEditor, default_name};
use crate::ui::panels::side_dock::empty_state;
use crate::ui::tabs::{SessionTab, current_page};
use crate::ui::widgets::{confirm, set_data, set_margins, window_of, wrapped_label};

/// Root widget data key: the panel keeps itself alive with its widgets.
const PANEL_KEY: &str = "wayterm-macros-panel";
const EMPTY: &str = "empty";
const LIST: &str = "list";
const NEEDS_TERMINAL: &str = "Open a connected terminal tab (SSH, local shell or serial) first.";

/// The panel. Clones share it.
#[derive(Clone)]
pub struct MacrosPanel {
    inner: Rc<PanelInner>,
}

struct PanelInner {
    root: gtk4::Box,
    store: Rc<SessionStore>,
    notebook: gtk4::Notebook,
    stack: gtk4::Stack,
    list: gtk4::ListBox,
    record: IconButton,
    play: IconButton,
    edit: gtk4::Button,
    delete: gtk4::Button,
    status: gtk4::Label,
    /// The listed macros, in row order.
    macros: RefCell<Vec<Macro>>,
    /// The tap of the tab being recorded.
    recording: RefCell<Option<InputTap>>,
    playing: RefCell<Option<Playback>>,
}

impl MacrosPanel {
    /// The panel over `store`'s macros, acting on `notebook`'s current tab.
    pub fn new(store: Rc<SessionStore>, notebook: &gtk4::Notebook) -> Self {
        let record = IconButton::new("media-record-symbolic", "Record");
        record
            .button
            .set_tooltip_text(Some("Record what you type in the current terminal tab"));

        let status = wrapped_label("");
        status.add_css_class("dim-label");
        status.set_visible(false);

        let list = gtk4::ListBox::new();
        list.set_selection_mode(gtk4::SelectionMode::Single);
        // A click selects; only a double-click (or Enter) plays.
        list.set_activate_on_single_click(false);
        list.add_css_class("navigation-sidebar");
        let scrolled = gtk4::ScrolledWindow::builder()
            .child(&list)
            .vexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        let stack = gtk4::Stack::new();
        stack.set_vexpand(true);
        stack.add_named(
            &empty_state(
                "wayterm-macro-symbolic",
                "No macros yet\nPress Record, type in a terminal tab, then press Stop.",
            ),
            Some(EMPTY),
        );
        stack.add_named(&scrolled, Some(LIST));

        let play = IconButton::new("media-playback-start-symbolic", "Play");
        play.button
            .set_tooltip_text(Some("Play the macro into the current terminal tab"));
        let edit = gtk4::Button::with_label("Edit");
        let delete = gtk4::Button::with_label("Delete");
        // Clicking leaves keyboard focus in the terminal being recorded
        // or played into.
        for button in [&record.button, &play.button, &edit, &delete] {
            button.set_focus_on_click(false);
        }
        let toolbar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        // Equal widths: Play turning into Stop moves nothing.
        toolbar.set_homogeneous(true);
        toolbar.append(&play.button);
        toolbar.append(&edit);
        toolbar.append(&delete);

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        set_margins(&root, 6);
        root.append(&record.button);
        root.append(&status);
        root.append(&stack);
        root.append(&toolbar);

        let inner = Rc::new(PanelInner {
            root,
            store,
            notebook: notebook.clone(),
            stack,
            list,
            record,
            play,
            edit,
            delete,
            status,
            macros: RefCell::default(),
            recording: RefCell::default(),
            playing: RefCell::default(),
        });
        inner.connect_signals();
        let panel = Self { inner };
        panel.refresh(None);
        set_data(&panel.inner.root, PANEL_KEY, panel.clone());
        panel
    }

    pub fn widget(&self) -> &gtk4::Widget {
        self.inner.root.upcast_ref()
    }

    /// Reload the list from the store, selecting `select` if listed.
    pub fn refresh(&self, select: Option<i64>) {
        self.inner.refresh(select);
    }

    /// Start recording the current tab; `false` (with a note) without a
    /// connected terminal.
    pub fn start_recording(&self) -> bool {
        self.inner.start_recording()
    }

    /// Stop recording and return the steps; `None` when not recording.
    pub fn stop_recording(&self) -> Option<Vec<MacroStep>> {
        self.inner.stop_recording()
    }

    /// Play the selected macro into the current tab, or stop the one
    /// playing.
    pub fn toggle_play(&self) {
        self.inner.toggle_play();
    }
}

impl PanelInner {
    fn connect_signals(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.record.button.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.toggle_record();
            }
        });
        let weak = Rc::downgrade(self);
        self.play.button.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.toggle_play();
            }
        });
        let weak = Rc::downgrade(self);
        self.edit.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.edit_selected();
            }
        });
        let weak = Rc::downgrade(self);
        self.delete.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.delete_selected();
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_selected_rows_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.update_buttons();
            }
        });
        // Double-click or Enter on a macro plays it.
        let weak = Rc::downgrade(self);
        self.list.connect_row_activated(move |_, _| {
            if let Some(inner) = weak.upgrade()
                && inner.playing.borrow().is_none()
            {
                inner.toggle_play();
            }
        });
        // A double-click plays on its second press, and the list takes the
        // focus back on the release: hand it on again after that.
        let click = gtk4::GestureClick::new();
        let weak = Rc::downgrade(self);
        click.connect_released(move |_, presses, _, y| {
            if presses > 1
                && let Some(inner) = weak.upgrade()
                && inner.list.row_at_y(y as i32).is_some()
            {
                // From idle: the list handles this release after we do.
                glib::idle_add_local_once(move || inner.focus_terminal());
            }
        });
        self.list.add_controller(click);
    }

    fn focus_terminal(&self) {
        if let Some(terminal) = SessionTab::active_terminal(&self.notebook) {
            terminal.widget().grab_focus();
        }
    }

    fn refresh(&self, select: Option<i64>) {
        let macros = self.store.list_macros().unwrap_or_else(|err| {
            tracing::warn!(error = %err, "failed to load macros");
            Vec::new()
        });
        self.list.remove_all();
        for m in &macros {
            self.list.append(&macro_row(m));
        }
        let index = select.and_then(|id| macros.iter().position(|m| m.id == id));
        self.stack
            .set_visible_child_name(if macros.is_empty() { EMPTY } else { LIST });
        *self.macros.borrow_mut() = macros;
        if let Some(row) = index.and_then(|i| self.list.row_at_index(i as i32)) {
            self.list.select_row(Some(&row));
        }
        self.update_buttons();
    }

    fn selected(&self) -> Option<Macro> {
        let index = self.list.selected_row()?.index();
        self.macros
            .borrow()
            .get(usize::try_from(index).ok()?)
            .cloned()
    }

    fn update_buttons(&self) {
        let recording = self.recording.borrow().is_some();
        let playing = self.playing.borrow().is_some();
        let selected = self.selected().is_some();
        if recording {
            self.record.set("media-playback-stop-symbolic", "Stop");
            self.record.button.add_css_class("destructive-action");
        } else {
            self.record.set("media-record-symbolic", "Record");
            self.record.button.remove_css_class("destructive-action");
        }
        if playing {
            self.play.set("media-playback-stop-symbolic", "Stop");
        } else {
            self.play.set("media-playback-start-symbolic", "Play");
        }
        self.play.button.set_sensitive(playing || selected);
        self.edit.set_sensitive(selected);
        self.delete.set_sensitive(selected);
    }

    fn set_status(&self, text: &str) {
        self.status.set_text(text);
        self.status.set_visible(!text.is_empty());
    }

    fn toggle_record(self: &Rc<Self>) {
        if self.recording.borrow().is_some() {
            self.finish_recording();
        } else {
            self.start_recording();
        }
    }

    fn start_recording(&self) -> bool {
        let Some(tap) = SessionTab::active_input_tap(&self.notebook)
            .filter(|_| SessionTab::has_live_terminal(&self.notebook))
        else {
            self.set_status(NEEDS_TERMINAL);
            return false;
        };
        tap.start_recording();
        *self.recording.borrow_mut() = Some(tap);
        self.set_status("Recording. Type in the terminal, then press Stop.");
        self.update_buttons();
        self.focus_terminal();
        true
    }

    fn stop_recording(&self) -> Option<Vec<MacroStep>> {
        let tap = self.recording.borrow_mut().take()?;
        self.set_status("");
        self.update_buttons();
        tap.stop_recording()
    }

    /// Stop, and open what was recorded in the editor; Save stores it.
    fn finish_recording(&self) {
        let steps = self.stop_recording().unwrap_or_default();
        if steps.is_empty() {
            self.set_status("Nothing was recorded.");
            return;
        }
        let recorded = Macro {
            id: 0,
            name: default_name(&self.macros.borrow()),
            steps,
        };
        self.edit_and_store("New Macro", recorded, |m| self.store.insert_macro(m));
    }

    fn toggle_play(self: &Rc<Self>) {
        // Taken first: `stop` reports back through `on_done`, which
        // clears the slot too.
        let playing = self.playing.borrow_mut().take();
        if let Some(playback) = playing {
            playback.stop();
            return;
        }
        let Some(m) = self.selected() else {
            return;
        };
        // The tab it plays into, whichever is in view later on.
        let Some((page, terminal)) = current_page(&self.notebook)
            .filter(SessionTab::page_has_live_terminal)
            .zip(SessionTab::active_terminal(&self.notebook))
        else {
            self.set_status(NEEDS_TERMINAL);
            return;
        };
        let page = page.downgrade();
        let weak = Rc::downgrade(self);
        let playback = Playback::start(
            &glib::MainContext::default(),
            m.steps,
            &terminal,
            move || {
                page.upgrade()
                    .is_some_and(|page| SessionTab::page_has_live_terminal(&page))
            },
            move |end| {
                if let Some(inner) = weak.upgrade() {
                    inner.playing.borrow_mut().take();
                    inner.set_status(match end {
                        PlaybackEnd::TerminalGone => "Playback ended: the terminal closed.",
                        PlaybackEnd::Finished | PlaybackEnd::Stopped => "",
                    });
                    inner.update_buttons();
                }
            },
        );
        *self.playing.borrow_mut() = Some(playback);
        // What is typed next, Enter above all, is for the terminal; on the
        // list it would play the macro again.
        terminal.widget().grab_focus();
        self.set_status(&format!("Playing “{}”…", m.name));
        self.update_buttons();
    }

    fn edit_selected(&self) {
        let Some(current) = self.selected() else {
            return;
        };
        self.edit_and_store("Edit Macro", current, |m| {
            self.store.update_macro(m).map(|()| m.id)
        });
    }

    /// Edit `m`, and `store` what the editor saves. A failed save opens
    /// the editor on the unsaved macro again: only Cancel gives it up.
    fn edit_and_store(
        &self,
        title: &str,
        mut m: Macro,
        store: impl Fn(&Macro) -> rusqlite::Result<i64>,
    ) {
        let parent = window_of(&self.root);
        let mut failure: Option<String> = None;
        loop {
            let editor = MacroEditor::new(parent.as_ref(), title, &m);
            if let Some(failure) = &failure {
                editor.show_error(failure);
            }
            let Some(edited) = editor.run() else {
                break;
            };
            match store(&edited) {
                Ok(id) => {
                    self.refresh(Some(id));
                    break;
                }
                Err(err) => {
                    let message = format!("Could not save the macro: {err}");
                    self.set_status(&message);
                    failure = Some(message);
                    m = edited;
                }
            }
        }
        // The save error goes with the editor; any other status stays.
        if failure.is_some_and(|message| self.status.text() == message) {
            self.set_status("");
        }
    }

    fn delete_selected(self: &Rc<Self>) {
        let Some(m) = self.selected() else {
            return;
        };
        let weak = Rc::downgrade(self);
        let parent = window_of(&self.root);
        confirm(
            parent.as_ref(),
            &format!("Delete “{}”?", m.name),
            "The macro is deleted for good.",
            "Delete",
            move || {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                match inner.store.delete_macro(m.id) {
                    Ok(()) => inner.refresh(None),
                    Err(err) => inner.set_status(&format!("Could not delete the macro: {err}")),
                }
            },
        );
    }
}

/// A macro's row: its name over its summary.
fn macro_row(m: &Macro) -> gtk4::Box {
    let name = gtk4::Label::new(Some(&m.name));
    name.set_xalign(0.0);
    name.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    let detail = gtk4::Label::new(Some(&m.summary()));
    detail.set_xalign(0.0);
    detail.add_css_class("dim-label");
    detail.add_css_class("caption");
    let row = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    set_margins(&row, 6);
    row.append(&name);
    row.append(&detail);
    row
}

/// A button showing an icon and a label, both changeable.
struct IconButton {
    button: gtk4::Button,
    image: gtk4::Image,
    label: gtk4::Label,
}

impl IconButton {
    fn new(icon: &str, text: &str) -> Self {
        let image = gtk4::Image::from_icon_name(icon);
        let label = gtk4::Label::new(Some(text));
        let content = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        content.set_halign(gtk4::Align::Center);
        content.append(&image);
        content.append(&label);
        let button = gtk4::Button::new();
        button.set_child(Some(&content));
        Self {
            button,
            image,
            label,
        }
    }

    fn set(&self, icon: &str, text: &str) {
        self.image.set_icon_name(Some(icon));
        self.label.set_text(text);
    }
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::terminal::{
        BackendKind, TerminalBackend, TerminalEvent, TerminalHandle, create_terminal,
        create_terminal_for,
    };

    fn spin_until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out");
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn drain(handle: &mut TerminalHandle) -> Vec<u8> {
        let mut out = Vec::new();
        while let Ok(event) = handle.events.try_recv() {
            if let TerminalEvent::DataOut(bytes) = event {
                out.extend(bytes);
            }
        }
        out
    }

    fn step(delay_ms: u32, keys: &[u8]) -> MacroStep {
        MacroStep {
            delay_ms,
            keys: keys.to_vec(),
        }
    }

    /// The list comes from the store, by name; the toolbar follows the
    /// selection; without a connected terminal, Record and Play explain.
    pub(in crate::ui) fn panel_lists_macros_and_needs_a_terminal() {
        let store = Rc::new(SessionStore::in_memory().unwrap());
        let notebook = gtk4::Notebook::new();
        let panel = MacrosPanel::new(store.clone(), &notebook);
        let inner = &panel.inner;
        assert_eq!(inner.stack.visible_child_name().as_deref(), Some(EMPTY));

        for name in ["zeta", "Alpha"] {
            store
                .insert_macro(&Macro {
                    id: 0,
                    name: name.into(),
                    steps: vec![step(0, b"x")],
                })
                .unwrap();
        }
        panel.refresh(None);
        assert_eq!(inner.stack.visible_child_name().as_deref(), Some(LIST));
        let names: Vec<String> = inner
            .macros
            .borrow()
            .iter()
            .map(|m| m.name.clone())
            .collect();
        assert_eq!(names, ["Alpha", "zeta"]);
        assert!(!inner.play.button.is_sensitive() && !inner.edit.is_sensitive());
        assert!(
            !inner.list.activates_on_single_click(),
            "a click must not play"
        );

        let zeta = inner.macros.borrow()[1].id;
        panel.refresh(Some(zeta));
        assert_eq!(inner.selected().map(|m| m.name).as_deref(), Some("zeta"));
        assert!(inner.play.button.is_sensitive() && inner.delete.is_sensitive());

        assert!(!panel.start_recording());
        panel.toggle_play();
        assert_eq!(inner.status.text(), NEEDS_TERMINAL);
        assert!(inner.playing.borrow().is_none());
    }

    /// Every widget of type `W` under `widget`, in tree order.
    fn all<W: IsA<gtk4::Widget>>(widget: &impl IsA<gtk4::Widget>) -> Vec<W> {
        let widget = widget.upcast_ref::<gtk4::Widget>();
        let mut found: Vec<W> = widget.downcast_ref::<W>().cloned().into_iter().collect();
        let mut child = widget.first_child();
        while let Some(widget) = child {
            found.extend(all::<W>(&widget));
            child = widget.next_sibling();
        }
        found
    }

    /// What one editor showed: its name and key fields, and its error.
    type Shown = (Vec<String>, String);

    /// Answer every editor that opens over `window`, in order: note what
    /// it shows, then let `answer` act on it. The editor is modal, so this
    /// runs from the loop it spins.
    fn on_each_editor(
        window: &gtk4::Window,
        seen: &Rc<RefCell<Vec<Shown>>>,
        answer: impl Fn(usize, &gtk4::Window) + 'static,
    ) -> glib::SourceId {
        let (window, seen) = (window.clone(), seen.clone());
        let mut last = None;
        glib::timeout_add_local(Duration::from_millis(5), move || {
            let open = gtk4::Window::list_toplevels()
                .into_iter()
                .filter_map(|toplevel| toplevel.downcast::<gtk4::Window>().ok())
                .find(|w| w.is_visible() && w.transient_for().as_ref() == Some(&window));
            if let Some(editor) = open
                && last.as_ref() != Some(&editor)
            {
                let entries = all::<gtk4::Entry>(&editor);
                let error = all::<gtk4::Label>(&editor)
                    .into_iter()
                    .find(|label| label.has_css_class("error") && label.get_visible())
                    .map(|label| label.text().to_string());
                seen.borrow_mut().push((
                    entries.iter().map(|e| e.text().to_string()).collect(),
                    error.unwrap_or_default(),
                ));
                answer(seen.borrow().len() - 1, &editor);
                last = Some(editor);
            }
            glib::ControlFlow::Continue
        })
    }

    fn click(editor: &gtk4::Window, label: &str) {
        let buttons = all::<gtk4::Button>(editor);
        let button = buttons.iter().find(|b| b.label().as_deref() == Some(label));
        button.expect("an editor button").emit_clicked();
    }

    /// A macro the store refuses is not lost: the editor opens on it again,
    /// with the reason, until it is saved or cancelled.
    pub(in crate::ui) fn a_macro_that_cannot_be_saved_stays_in_the_editor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Rc::new(SessionStore::open(&path).unwrap());
        let sql = {
            let path = path.clone();
            move |statement: &str| {
                let db = rusqlite::Connection::open(&path).unwrap();
                db.execute_batch(statement).unwrap();
            }
        };
        let refuse = |what| {
            sql(&format!(
                "CREATE TRIGGER refuse BEFORE {what} ON macros \
                 BEGIN SELECT RAISE(ABORT, 'no room left'); END;"
            ));
        };
        let notebook = gtk4::Notebook::new();
        let page = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        notebook.append_page(&page, None::<&gtk4::Widget>);
        let terminal = create_terminal();
        let backend: Arc<dyn TerminalBackend> = terminal.backend.clone();
        let (mut pump_end, tap) = InputTap::wrap(terminal, &glib::MainContext::default());
        SessionTab::set_live_terminal_for_page(page.upcast_ref(), backend.clone(), tap);
        let panel = MacrosPanel::new(store.clone(), &notebook);
        let window = gtk4::Window::new();
        window.set_child(Some(panel.widget()));
        window.present();
        let seen = Rc::new(RefCell::new(Vec::new()));

        // A recording: the first save fails, the second goes through.
        refuse("INSERT");
        assert!(panel.start_recording());
        backend.send_input(b"ls\r");
        let mut forwarded = Vec::new();
        spin_until(|| {
            forwarded.extend(drain(&mut pump_end));
            forwarded == b"ls\r"
        });
        let driver = on_each_editor(&window, &seen, {
            let sql = sql.clone();
            move |nth, editor| {
                if nth == 1 {
                    sql("DROP TRIGGER refuse");
                }
                click(editor, if nth < 2 { "Save" } else { "Cancel" });
            }
        });
        panel.inner.finish_recording();
        driver.remove();
        let keys = vec!["Macro 1".to_string(), "ls<Enter>".to_string()];
        assert_eq!(seen.borrow().len(), 2, "the editor opens again");
        assert_eq!(seen.borrow()[1].0, keys);
        assert!(seen.borrow()[1].1.ends_with("no room left"));
        let saved = store.list_macros().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].steps, [step(0, b"ls\r")]);

        // An edit: what was changed is still there, and Cancel drops it.
        refuse("UPDATE");
        panel.refresh(Some(saved[0].id));
        seen.borrow_mut().clear();
        let driver = on_each_editor(&window, &seen, |nth, editor| {
            if nth == 0 {
                all::<gtk4::Entry>(editor)[0].set_text("renamed");
            }
            click(editor, if nth == 0 { "Save" } else { "Cancel" });
        });
        panel.inner.edit_selected();
        driver.remove();
        assert_eq!(seen.borrow().len(), 2, "the editor opens again");
        assert_eq!(seen.borrow()[1].0[0], "renamed");
        assert!(seen.borrow()[1].1.ends_with("no room left"));
        assert_eq!(store.list_macros().unwrap()[0].name, "Macro 1");
        assert_eq!(panel.inner.status.text(), "", "the error goes with it");

        // An edit saved while a macro plays leaves its status in place.
        sql("DROP TRIGGER refuse");
        let slow = store
            .insert_macro(&Macro {
                id: 0,
                name: "slow".into(),
                steps: vec![step(60_000, b"x")],
            })
            .unwrap();
        panel.refresh(Some(slow));
        panel.toggle_play();
        let driver = on_each_editor(&window, &seen, |_, editor| click(editor, "Save"));
        panel.inner.edit_selected();
        driver.remove();
        assert_eq!(panel.inner.status.text(), "Playing “slow”…");
        panel.toggle_play();
        window.destroy();
    }

    /// Playing moves the keyboard to the terminal, so that Enter or Space
    /// answers what the macro ran instead of playing it again.
    pub(in crate::ui) fn playing_moves_the_focus_to_the_terminal() {
        let store = Rc::new(SessionStore::in_memory().unwrap());
        let id = store
            .insert_macro(&Macro {
                id: 0,
                name: "uptime".into(),
                steps: vec![step(0, b"uptime\r")],
            })
            .unwrap();
        let notebook = gtk4::Notebook::new();
        let terminal = create_terminal();
        let backend: Arc<dyn TerminalBackend> = terminal.backend.clone();
        let (mut pump_end, tap) = InputTap::wrap(terminal, &glib::MainContext::default());
        let shown = backend.widget();
        shown.set_hexpand(true);
        let page = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        page.append(&shown);
        notebook.append_page(&page, None::<&gtk4::Widget>);
        SessionTab::set_live_terminal_for_page(page.upcast_ref(), backend, tap);
        let panel = MacrosPanel::new(store, &notebook);
        let both = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        both.append(panel.widget());
        both.append(&notebook);
        let window = gtk4::Window::new();
        window.set_child(Some(&both));
        window.present();
        panel.refresh(Some(id));
        let row = panel.inner.list.row_at_index(0).unwrap();
        let in_terminal = || {
            gtk4::prelude::GtkWindowExt::focus(&window)
                .is_some_and(|focus| focus == shown || focus.is_ancestor(&shown))
        };
        let mut played = Vec::new();
        let mut finish = |count| {
            spin_until(|| {
                played.extend(drain(&mut pump_end));
                panel.inner.playing.borrow().is_none() && played.len() >= count
            });
        };

        // The Play button, and then Enter or double-click on the row.
        row.grab_focus();
        assert!(!in_terminal());
        panel.toggle_play();
        assert!(in_terminal(), "after Play");
        finish(7);

        row.grab_focus();
        row.activate();
        assert!(in_terminal(), "after activating the row");
        finish(14);

        // A real one: the list takes the focus back on release.
        row.grab_focus();
        spin_until(|| row.width() > 0);
        double_click(&window, &row);
        finish(21);
        spin_until(in_terminal);
        window.destroy();
    }

    /// Click `widget` in `window` twice, as the pointer would.
    fn double_click(window: &gtk4::Window, widget: &impl IsA<gtk4::Widget>) {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt, MOTION_NOTIFY_EVENT,
        };
        use x11rb::protocol::xtest::ConnectionExt as _;

        let (conn, screen) = x11rb::connect(None).expect("x11rb connect under xvfb");
        let root = conn.setup().roots[screen].root;
        let surface = window.surface().unwrap();
        let surface = surface.downcast::<gdk4_x11::X11Surface>().unwrap();
        let xid = u32::try_from(surface.xid()).unwrap();
        let bounds = widget.compute_bounds(window).unwrap();
        let (left, top) = window.surface_transform();
        let x = f64::from(bounds.x() + bounds.width() / 2.0) + left;
        let y = f64::from(bounds.y() + bounds.height() / 2.0) + top;
        let at = conn.translate_coordinates(xid, root, x as i16, y as i16);
        let at = at.unwrap().reply().unwrap();
        let fake = |kind, detail| {
            conn.xtest_fake_input(kind, detail, 0, root, at.dst_x, at.dst_y, 0)
                .unwrap()
                .check()
                .unwrap();
        };
        fake(MOTION_NOTIFY_EVENT, 0);
        for _ in 0..2 {
            fake(BUTTON_PRESS_EVENT, 1);
            fake(BUTTON_RELEASE_EVENT, 1);
        }
    }

    /// What a terminal answers when a program asks it something (vim, fzf
    /// and tmux do) goes out like typed input; recording leaves it out,
    /// from either backend.
    pub(in crate::ui) fn recording_leaves_out_terminal_replies() {
        // Attributes, status, mode, keyboard, version, setting, colour and
        // size queries; the cursor position last, to wait for.
        const QUERIES: &[u8] = b"\x1b[c\x1b[>c\x1b[=c\x1b[5n\x1b[?6n\x1b[?2004$p\
            \x1b[?u\x1b[>q\x1bP$qm\x1b\\\x1b]4;1;?\x07\x1b[18t\x1b[6n";
        let has = |sent: &[u8], part: &[u8]| sent.windows(part.len()).any(|w| w == part);
        for kind in [BackendKind::Vte, BackendKind::Ghostty] {
            let terminal = create_terminal_for(kind);
            let backend = terminal.backend.clone();
            let (mut pump_end, tap) = InputTap::wrap(terminal, &glib::MainContext::default());
            tap.start_recording();
            backend.write(QUERIES);
            let mut sent = Vec::new();
            spin_until(|| {
                sent.extend(drain(&mut pump_end));
                has(&sent, b"\x1b[1;1R")
            });
            for reply in [&b"\x1b[0n"[..], b"rgb:", b"\x1bP"] {
                assert!(has(&sent, reply), "{kind:?}: {}", sent.escape_ascii());
            }
            backend.send_input(b"ls");
            spin_until(|| {
                sent.extend(drain(&mut pump_end));
                sent.ends_with(b"ls")
            });

            let steps = tap.stop_recording().expect("was recording");
            let keys: Vec<u8> = steps.iter().flat_map(|s| s.keys.clone()).collect();
            assert_eq!(keys.escape_ascii().to_string(), "ls", "{kind:?}");
        }
    }

    /// Record from a real VTE terminal (its input arrives through
    /// `send_input`, the keystroke path), then play a macro back into it:
    /// both legs reach the pump's end of the channel.
    pub(in crate::ui) fn panel_records_and_plays_through_the_terminal() {
        let store = Rc::new(SessionStore::in_memory().unwrap());
        let notebook = gtk4::Notebook::new();
        let page = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        notebook.append_page(&page, None::<&gtk4::Widget>);
        let terminal = create_terminal();
        let backend: Arc<dyn TerminalBackend> = terminal.backend.clone();
        let (mut pump_end, tap) = InputTap::wrap(terminal, &glib::MainContext::default());
        SessionTab::set_live_terminal_for_page(page.upcast_ref(), backend.clone(), tap);
        let panel = MacrosPanel::new(store.clone(), &notebook);

        assert!(panel.start_recording());
        assert_eq!(panel.inner.record.label.text(), "Stop");
        backend.send_input(b"ls");
        backend.send_input(b"\r");
        // Not UTF-8: skips VTE's `commit` but is still recorded, in order.
        backend.send_input(&[0xff]);
        let mut forwarded = Vec::new();
        spin_until(|| {
            forwarded.extend(drain(&mut pump_end));
            forwarded.len() == 4
        });
        assert_eq!(forwarded, b"ls\r\xff");
        let steps = panel.stop_recording().expect("was recording");
        let keys: Vec<u8> = steps.iter().flat_map(|s| s.keys.clone()).collect();
        assert_eq!(keys, b"ls\r\xff");
        assert_eq!(panel.inner.record.label.text(), "Record");

        let id = store
            .insert_macro(&Macro {
                id: 0,
                name: "uptime".into(),
                steps: vec![step(0, b"uptime"), step(20, b"\r")],
            })
            .unwrap();
        panel.refresh(Some(id));
        panel.toggle_play();
        assert_eq!(panel.inner.play.label.text(), "Stop");
        let mut played = Vec::new();
        // The last step goes out in the poll that ends playback; the
        // relay forwards it on a later iteration.
        spin_until(|| {
            played.extend(drain(&mut pump_end));
            panel.inner.playing.borrow().is_none() && played.len() >= 7
        });
        assert_eq!(played, b"uptime\r");
        assert_eq!(panel.inner.play.label.text(), "Play");
    }
}
