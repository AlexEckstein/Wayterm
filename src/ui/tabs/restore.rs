//! Keeping the open-tab list saved and reopening it at launch (doc 03
//! §Restoring tabs). [`crate::store::open_tabs`] owns the stored format and
//! [`super::state`] the display-free ordering rules; this is the notebook side.
//!
//! Saves happen on tab open, close, and rename, debounced so a rename is
//! one write rather than one per keystroke, and once more on exit. Restored
//! session tabs connect as they open, like new ones but without the
//! duplicate-tmux notice and the key login offer; a tab whose session is
//! gone, or cannot be read, reopens detached.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gtk4::glib;
use gtk4::prelude::*;

use crate::store::SessionStore;
use crate::ui::dialogs::host_picker::{LOCAL_SHELL_ID, local_shell_session};
use crate::ui::tabs::label;
use crate::ui::tabs::state::{self, PageInfo, TabState};
use crate::ui::tabs::{SessionTab, session_id_of};
use crate::ui::widgets::{centered_label, data, set_data};

/// A page's creation time (unix millis), so restored tabs keep their age.
const TAB_CREATED_AT_KEY: &str = "wayterm-tab-created-at";
/// The session of a detached page whose row could not be read, still saved
/// with its tab.
const UNREAD_SESSION_KEY: &str = "wayterm-tab-unread-session";

/// Quiet time before a save, so a rename (one signal per keystroke) is a
/// single write.
const SAVE_DEBOUNCE: Duration = Duration::from_secs(2);

/// Mirrors a notebook's tabs into the store. Owned by the window; the
/// notebook's handlers only hold weak references.
pub struct TabPersistence {
    notebook: gtk4::Notebook,
    /// The welcome tab, rebuilt every launch and never saved. Found by
    /// identity, so reordering cannot mistake another tab for it.
    home: gtk4::Widget,
    store: Rc<SessionStore>,
    /// The pending save, re-armed by every change.
    timer: RefCell<Option<glib::SourceId>>,
}

impl TabPersistence {
    pub fn new(notebook: gtk4::Notebook, home: gtk4::Widget, store: Rc<SessionStore>) -> Rc<Self> {
        Rc::new(Self {
            notebook,
            home,
            store,
            timer: RefCell::new(None),
        })
    }

    /// Reopen the saved tabs in order and focus the last one; returns how
    /// many were reopened. A corrupt list costs one launch's layout, never
    /// the launch.
    pub fn restore(self: &Rc<Self>) -> usize {
        let saved = match self.store.load_open_tabs() {
            Ok(tabs) => tabs,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "could not read the saved tab list; starting with none"
                );
                return 0;
            }
        };
        let ordered = state::sorted_for_restore(&saved);
        for tab in &ordered {
            self.open_restored(tab);
        }
        if !ordered.is_empty() {
            // Clamped defensively to the pages that exist.
            let page = state::restore_page_index(ordered.len() - 1)
                .min(self.notebook.n_pages().saturating_sub(1));
            self.notebook.set_current_page(Some(page));
        }
        ordered.len()
    }

    /// Start watching the notebook; call after [`restore`](Self::restore).
    pub fn install(self: &Rc<Self>) {
        for page_num in 0..self.notebook.n_pages() {
            self.observe_page(page_num);
        }
        let weak = Rc::downgrade(self);
        self.notebook.connect_page_added(move |_, _, page_num| {
            if let Some(this) = weak.upgrade() {
                this.observe_page(page_num);
                this.schedule_save();
            }
        });
        let weak = Rc::downgrade(self);
        self.notebook.connect_page_removed(move |_, _, _| {
            if let Some(this) = weak.upgrade() {
                this.schedule_save();
            }
        });
    }

    /// Note a change: the save runs once `SAVE_DEBOUNCE` has passed
    /// without another. The trailing-edge timer is the debounce, on the
    /// main loop's monotonic clock, so a wall-clock step cannot lose it.
    pub fn schedule_save(self: &Rc<Self>) {
        self.cancel_timer();
        let this = self.clone();
        let id = glib::timeout_add_local_once(SAVE_DEBOUNCE, move || {
            // A fired source is gone; removing it again would be a GLib
            // error, so just forget the id.
            this.timer.take();
            this.save_now();
        });
        self.timer.replace(Some(id));
    }

    /// Write now, dropping any pending save (the exit path).
    pub fn flush(self: &Rc<Self>) {
        self.cancel_timer();
        self.save_now();
    }

    fn cancel_timer(&self) {
        if let Some(id) = self.timer.take() {
            id.remove();
        }
    }

    /// The tabs to persist, in tab-bar order.
    pub fn current_states(&self) -> Vec<TabState> {
        let pages: Vec<PageInfo> = (0..self.notebook.n_pages())
            .filter_map(|page_num| self.page_info(page_num))
            .collect();
        let home = self.notebook.page_num(&self.home).map(|n| n as usize);
        state::states_from_pages(&pages, home)
    }

    fn save_now(&self) {
        if let Err(err) = self.store.save_open_tabs(&self.current_states()) {
            tracing::warn!(error = %err, "failed to save the open tab list");
        }
    }

    /// Stamp a page's age and re-save when its label text changes
    /// (GtkNotebook has no "label changed" signal).
    fn observe_page(self: &Rc<Self>, page_num: u32) {
        let Some(content) = self.notebook.nth_page(Some(page_num)) else {
            return;
        };
        if data::<i64>(&content, TAB_CREATED_AT_KEY).is_none() {
            set_data(&content, TAB_CREATED_AT_KEY, state::now_ms());
        }
        let Some(tab_label) = self.notebook.tab_label(&content) else {
            return;
        };
        if let Some(label) = label::name_label(&tab_label) {
            let weak = Rc::downgrade(self);
            label.connect_label_notify(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.schedule_save();
                }
            });
        }
    }

    fn open_restored(&self, tab: &TabState) {
        // The New Tab picker's local shell is unsaved: it has its own id.
        let config = tab.session_id.map(|id| match id {
            LOCAL_SHELL_ID => (id, Ok(local_shell_session())),
            id => (id, self.store.get_session(id)),
        });
        let content = match config {
            Some((_, Ok(config))) => SessionTab::restore(&self.notebook, &config, &self.store),
            Some((id, Err(err))) => {
                tracing::warn!(
                    session = id,
                    error = %err,
                    "could not load a saved tab's session; restoring it unconnected"
                );
                let content = self.open_detached(&tab.label);
                // Only a deleted row ends the tab's link to its session: one
                // a newer version wrote, or a database fault, may pass.
                if !matches!(err, rusqlite::Error::QueryReturnedNoRows) {
                    set_data(&content, UNREAD_SESSION_KEY, id);
                }
                content
            }
            None => self.open_detached(&tab.label),
        };
        if tab.renamed
            && !tab.label.trim().is_empty()
            && let Some(tab_label) = self.notebook.tab_label(&content)
        {
            label::give_name(&tab_label, &tab.label);
        }
        set_data(&content, TAB_CREATED_AT_KEY, tab.created_at);
    }

    /// A tab with no session behind it: label and close button only.
    fn open_detached(&self, label: &str) -> gtk4::Widget {
        let content: gtk4::Widget =
            centered_label(&format!("{label}\nrestored without a live session")).upcast();
        let tab_label = super::build_tab_label(&self.notebook, &content, label);
        self.notebook.append_page(&content, Some(&tab_label));
        content
    }

    fn page_info(&self, page_num: u32) -> Option<PageInfo> {
        let content = self.notebook.nth_page(Some(page_num))?;
        let session_id =
            session_id_of(&content).or_else(|| data::<i64>(&content, UNREAD_SESSION_KEY));
        let tab_label = self.notebook.tab_label(&content);
        let shown = tab_label
            .as_ref()
            .and_then(label::name_label)
            .map(|label| label.text().to_string())
            .filter(|text| !text.trim().is_empty());
        let renamed = shown.is_some() && tab_label.as_ref().is_some_and(label::has_given_name);
        // An empty label would restore as a blank tab: fall back to the
        // session's stored name.
        let label = shown
            .or_else(|| Some(self.store.get_session(session_id?).ok()?.name))
            .unwrap_or_default();
        Some(PageInfo {
            session_id,
            label,
            renamed,
            created_at: data::<i64>(&content, TAB_CREATED_AT_KEY).unwrap_or_else(state::now_ms),
        })
    }
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests {
    use super::*;
    use crate::store::model::{SessionConfig, SessionType};

    /// A notebook as the window has it before restoring, Home alone, and
    /// the persistence over it.
    fn notebook_with_home(store: &Rc<SessionStore>) -> (gtk4::Notebook, Rc<TabPersistence>) {
        let notebook = gtk4::Notebook::new();
        let home = gtk4::Label::new(Some("Home"));
        notebook.append_page(&home, None::<&gtk4::Widget>);
        let tabs = TabPersistence::new(notebook.clone(), home.upcast(), store.clone());
        (notebook, tabs)
    }

    /// The names the tab bar shows, Home left out.
    fn shown_names(notebook: &gtk4::Notebook) -> Vec<String> {
        (1..notebook.n_pages())
            .filter_map(|page_num| notebook.nth_page(Some(page_num)))
            .filter_map(|page| notebook.tab_label(&page))
            .filter_map(|tab_label| label::name_label(&tab_label).map(|label| label.text().into()))
            .collect()
    }

    fn close_all(notebook: &gtk4::Notebook) {
        while notebook.n_pages() > 1 {
            notebook.remove_page(Some(1));
        }
    }

    /// A renamed tab comes back under its own name, not its session's.
    pub(in crate::ui) fn a_restored_tab_keeps_its_name() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _entered = runtime.enter();
        let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
        // No host, so nothing is dialled.
        let web = store
            .insert_session(&SessionConfig {
                name: "web".into(),
                session_type: SessionType::VNC,
                ..Default::default()
            })
            .unwrap();
        let given = |id, name, order| TabState {
            renamed: true,
            ..TabState::session(id, name, 0, order)
        };
        store
            .save_open_tabs(&[
                given(LOCAL_SHELL_ID, "build box", 0),
                given(web, "web logs", 1),
                given(web, " ", 2),
            ])
            .unwrap();

        let (notebook, tabs) = notebook_with_home(&store);
        assert_eq!(tabs.restore(), 3);
        // A blank label keeps the session's name, so no tab is nameless.
        assert_eq!(shown_names(&notebook), ["build box", "web logs", "web"]);
        close_all(&notebook);

        a_restored_sessionless_tabs_close_button_removes_it();
    }

    /// A restored tab with no session behind it closes from its label's
    /// close button at once, without a confirmation dialog.
    fn a_restored_sessionless_tabs_close_button_removes_it() {
        let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
        store
            .save_open_tabs(&[TabState::detached("scratch", 42, 0)])
            .unwrap();
        let (notebook, tabs) = notebook_with_home(&store);
        assert_eq!(tabs.restore(), 1);
        assert_eq!(notebook.n_pages(), 2);

        let page = notebook.nth_page(Some(1)).expect("the restored tab");
        let tab_label = notebook.tab_label(&page).expect("its tab label");
        assert_eq!(
            label::name_label(&tab_label)
                .map(|label| label.text().to_string())
                .as_deref(),
            Some("scratch")
        );
        let close = close_button_in(&tab_label).expect("a close button in the label");
        close.emit_clicked();

        assert_eq!(notebook.n_pages(), 1, "the close button left the tab open");
        assert!(notebook.page_num(&page).is_none());

        close_all(&notebook);
        tabs.flush();
    }

    fn close_button_in(root: &gtk4::Widget) -> Option<gtk4::Button> {
        if let Some(button) = root.downcast_ref::<gtk4::Button>()
            && button.tooltip_text().as_deref() == Some("Close tab")
        {
            return Some(button.clone());
        }
        let mut child = root.first_child();
        while let Some(node) = child {
            if let Some(button) = close_button_in(&node) {
                return Some(button);
            }
            child = node.next_sibling();
        }
        None
    }

    /// Rename Tab on `tab_label`: type `typed`, if anything, and press OK.
    fn rename(tab_label: &gtk4::Widget, typed: Option<&'static str>) {
        glib::idle_add_local_once(move || {
            let prompt = gtk4::Window::list_toplevels()
                .into_iter()
                .filter_map(|toplevel| toplevel.downcast::<gtk4::Window>().ok())
                .find(|w| w.is_visible() && w.title().as_deref() == Some("Rename Tab"))
                .expect("the prompt is up");
            if let Some(typed) = typed {
                let entry = prompt.child().and_then(|body| body.first_child());
                let entry = entry.and_downcast::<gtk4::Entry>().expect("an entry");
                entry.set_text(typed);
            }
            let ok = prompt.default_widget().and_downcast::<gtk4::Button>();
            ok.expect("OK").emit_clicked();
        });
        label::prompt_rename(tab_label);
    }

    /// Only a name given with Rename Tab outlives a restart: every other tab
    /// comes back under its session's name as it is by then.
    pub(in crate::ui) fn only_a_given_name_outlives_a_restart() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _entered = runtime.enter();
        let data = tempfile::tempdir().expect("temp dir");
        let path = data.path().join("wayterm.sqlite3");
        let store = Rc::new(SessionStore::open(&path).expect("store"));
        // No host, so nothing is dialled.
        let mut session = SessionConfig {
            name: "web".into(),
            session_type: SessionType::VNC,
            ..Default::default()
        };
        session.id = store.insert_session(&session).unwrap();

        let (notebook, tabs) = notebook_with_home(&store);
        let open = || {
            let page = SessionTab::open(&notebook, &session, &store);
            notebook.tab_label(&page).expect("a tab label")
        };
        rename(&open(), None);
        rename(&open(), Some("logs"));
        tabs.flush();
        close_all(&notebook);

        session.name = "shop".into();
        store.update_session(&session).unwrap();
        // A launch that cannot read the row keeps the given name too.
        let raw = rusqlite::Connection::open(&path).expect("second connection");
        let set_type = |kind: &str| {
            raw.execute("UPDATE sessions SET type = ?1", [kind])
                .unwrap();
        };
        set_type("\"Telnet\"");
        let (notebook, tabs) = notebook_with_home(&store);
        tabs.restore();
        tabs.flush();
        close_all(&notebook);

        set_type("\"vnc\"");
        let (notebook, tabs) = notebook_with_home(&store);
        tabs.restore();
        assert_eq!(shown_names(&notebook), ["shop", "logs"]);
        close_all(&notebook);

        a_rename_is_saved_from_the_name_label();
    }

    /// A rename of a session tab's name label is saved under the new name,
    /// marked as given by the user.
    fn a_rename_is_saved_from_the_name_label() {
        let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
        let mut session = SessionConfig {
            name: "web".into(),
            session_type: SessionType::VNC,
            ..Default::default()
        };
        session.id = store.insert_session(&session).unwrap();

        let (notebook, tabs) = notebook_with_home(&store);
        tabs.install();
        let page = SessionTab::open(&notebook, &session, &store);
        tabs.flush();
        assert!(
            tabs.timer.borrow().is_none(),
            "flush leaves no save pending"
        );

        let tab_label = notebook.tab_label(&page).expect("a tab label");
        rename(&tab_label, Some("logs"));
        assert!(tabs.timer.borrow().is_some(), "a rename schedules a save");

        let states = tabs.current_states();
        assert_eq!(states.len(), 1);
        assert_eq!(
            (states[0].label.as_str(), states[0].renamed),
            ("logs", true)
        );
        tabs.flush();
        let saved = store.load_open_tabs().expect("saved tabs");
        assert_eq!(saved.len(), 1);
        assert_eq!((saved[0].label.as_str(), saved[0].renamed), ("logs", true));

        name_label_on_built_and_bare_labels();

        close_all(&notebook);
        tabs.flush();
    }

    /// `name_label` finds the name label of a label built by
    /// `build_tab_label`, and returns `None` for a bare `GtkLabel` or a
    /// label box that did not come from `build_tab_label`.
    fn name_label_on_built_and_bare_labels() {
        let built = label::build_tab_label("start", || {});
        let name = label::name_label(&built).expect("the built label's name label");
        assert_eq!(name.text(), "start");
        label::give_name(&built, "given");
        assert_eq!(label::name_label(&built).unwrap().text(), "given");

        let bare = gtk4::Label::new(Some("bare"));
        assert!(label::name_label(bare.upcast_ref()).is_none());
        let plain_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        plain_box.append(&bare);
        assert!(label::name_label(plain_box.upcast_ref()).is_none());
    }

    /// A row that is there but cannot be read, as one a newer version wrote,
    /// keeps its tab; only a deleted row's tab is detached for good.
    pub(in crate::ui) fn a_tab_outlasts_an_unreadable_session_row() {
        let data = tempfile::tempdir().expect("temp dir");
        let path = data.path().join("wayterm.sqlite3");
        let store = Rc::new(SessionStore::open(&path).expect("store"));
        // No host, so nothing is dialled.
        let session = SessionConfig {
            name: "web".into(),
            session_type: SessionType::VNC,
            ..Default::default()
        };
        let unreadable = store.insert_session(&session).unwrap();
        let deleted = store.insert_session(&session).unwrap();
        store.delete_session(deleted).unwrap();
        let raw = rusqlite::Connection::open(&path).expect("second connection");
        let set_type = |kind: &str| {
            raw.execute(
                "UPDATE sessions SET type = ?1 WHERE id = ?2",
                rusqlite::params![kind, unreadable],
            )
            .unwrap();
        };
        set_type("\"Telnet\"");
        store
            .save_open_tabs(&[
                TabState::session(unreadable, "web", 0, 0),
                TabState::session(deleted, "gone", 0, 1),
            ])
            .unwrap();
        let saved_ids = || -> Vec<Option<i64>> {
            let saved = store.load_open_tabs().expect("saved tabs");
            saved.into_iter().map(|tab| tab.session_id).collect()
        };

        let (notebook, tabs) = notebook_with_home(&store);
        assert_eq!(tabs.restore(), 2);
        assert_eq!(shown_names(&notebook), ["web", "gone"]);
        tabs.flush();
        assert_eq!(saved_ids(), [Some(unreadable), None]);
        close_all(&notebook);

        // Once the row reads again, its tab is a session tab again.
        set_type("\"vnc\"");
        let (notebook, tabs) = notebook_with_home(&store);
        tabs.restore();
        let first = notebook.nth_page(Some(1)).expect("the first tab");
        assert_eq!(session_id_of(&first), Some(unreadable));
        close_all(&notebook);
    }
}
