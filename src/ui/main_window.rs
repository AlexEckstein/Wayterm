//! The main window (doc 01): the side dock — its icon strip and panel —
//! beside the tab notebook, the status bar below. It also owns the
//! window-wide connection supervisor and the router that decides which
//! tab drives the status bar.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gtk4::gio;
use gtk4::prelude::*;

use crate::hotkeys::engine::{ContextHost, focus_owns_keys};
use crate::hotkeys::{ActionContext, HotkeyEngine};
use crate::store::SessionStore;
use crate::transport::connection::SshConnection;
use crate::transport::supervisor::ConnectionSupervisor;
use crate::transport::types::TransportState;
use crate::ui::dialogs::{key_setup, tunnels};
use crate::ui::panels::macros_panel::MacrosPanel;
use crate::ui::panels::session_tree::SessionTree;
use crate::ui::panels::sftp_sidebar::{self, SftpButton};
use crate::ui::panels::side_dock::SideDock;
use crate::ui::status_bar::{StatusBar, on_items_changed, shown_items};
use crate::ui::tabs::restore::TabPersistence;
use crate::ui::tabs::{self, terminal_actions};
use crate::ui::tabs::{HostMonitor, PageStatus, SessionTab, current_page};
use crate::ui::translucency::{self, CHROME_CLASS};
use crate::ui::widgets::{data, set_data};
use crate::ui::{appearance, settings};

/// Window data keys.
pub(crate) const SUPERVISOR_KEY: &str = "wayterm-connection-supervisor";
const STATUS_ROUTER_KEY: &str = "wayterm-status-router";
const TAB_PERSISTENCE_KEY: &str = "wayterm-tab-persistence";

const TOGGLE_SFTP_ACTION: &str = "toggle_sftp";
/// The `sftp` context's actions and the toolbar button each presses.
const SFTP_ACTIONS: [(&str, SftpButton); 4] = [
    ("sftp_upload", SftpButton::Upload),
    ("sftp_download", SftpButton::Download),
    ("sftp_rename", SftpButton::Rename),
    ("sftp_delete", SftpButton::Delete),
];
/// The dock panel's starting width: room for the SFTP sidebar's columns.
const DOCK_PANEL_WIDTH: i32 = 320;

/// Lets only the notebook's current page drive the status bar, and never
/// pushes the same (page, state) twice, so the elapsed timer is not reset
/// for nothing.
struct StatusRouter {
    notebook: gtk4::Notebook,
    status_bar: Rc<StatusBar>,
    last: Option<(gtk4::Widget, TransportState)>,
    /// Samples the shown page's host while it is connected.
    monitor: Option<HostMonitor>,
}

impl StatusRouter {
    fn current(&self) -> Option<gtk4::Widget> {
        self.notebook
            .current_page()
            .and_then(|num| self.notebook.nth_page(Some(num)))
    }

    fn push(&mut self, page: &gtk4::Widget, status: PageStatus) {
        if self.current().as_ref() == Some(page) {
            self.show(page, status);
        }
    }

    /// Show `page`'s status as the current page's. `switch-page` calls this
    /// directly: GTK emits it before the notebook makes `page` current.
    fn show(&mut self, page: &gtk4::Widget, status: PageStatus) {
        if self.last.as_ref() == Some(&(page.clone(), status.state.clone())) {
            return;
        }
        let weak = page.downgrade();
        self.status_bar.set_live_source(Some(Rc::new(move || {
            weak.upgrade()
                .map(|page| SessionTab::live_status(&page))
                .unwrap_or_default()
        })));
        self.monitor = None;
        self.start_monitor(page, &status);
        self.render(page, &status);
        self.last = Some((page.clone(), status.state));
    }

    /// Sample `page`'s host for the shown items while it is connected.
    fn start_monitor(&mut self, page: &gtk4::Widget, status: &PageStatus) {
        if status.state == TransportState::Connected {
            self.monitor = SessionTab::start_monitor(page, shown_items().wanted());
        }
    }

    fn render(&self, page: &gtk4::Widget, status: &PageStatus) {
        self.status_bar.set_state(
            &status.state,
            &status.host,
            status.port,
            status.since.as_ref(),
            SessionTab::status_session(page).as_ref(),
        );
    }

    /// The shown items changed: show them, and restart the monitor when
    /// the figures it reads changed, so a hidden one stops being read.
    /// Before any switch (Home alone at launch) the current page is shown.
    fn items_changed(&mut self) {
        let Some(page) = self
            .last
            .clone()
            .map(|(page, _)| page)
            .or_else(|| self.current())
        else {
            return;
        };
        let status = SessionTab::page_status(&page).unwrap_or_default();
        let wanted = shown_items().wanted();
        if self.monitor.as_ref().map(HostMonitor::wanted) != Some(wanted) {
            self.monitor = None;
            self.start_monitor(&page, &status);
        }
        self.render(&page, &status);
    }
}

type StatusRouterCell = Rc<RefCell<StatusRouter>>;

/// Show `page`'s new state if it is the current page (no-op without a
/// window).
pub(crate) fn route_status(
    window: &gtk4::ApplicationWindow,
    page: &gtk4::Widget,
    status: PageStatus,
) {
    if let Some(router) = data::<StatusRouterCell>(window, STATUS_ROUTER_KEY) {
        router.borrow_mut().push(page, status);
    }
}

/// `children` in a box that keeps the theme's background, margins
/// included, while the window drops its own (doc 02 §Opacity).
fn chrome(orientation: gtk4::Orientation, children: &[&gtk4::Widget]) -> gtk4::Box {
    let chrome = gtk4::Box::new(orientation, 0);
    chrome.add_css_class(CHROME_CLASS);
    for child in children {
        chrome.append(*child);
    }
    chrome
}

pub struct MainWindow {
    window: gtk4::ApplicationWindow,
}

impl MainWindow {
    /// Build and present the window.
    pub fn new(
        app: &gtk4::Application,
        store: Rc<SessionStore>,
        hotkeys: Rc<RefCell<HotkeyEngine>>,
    ) -> Self {
        let notebook = gtk4::Notebook::new();
        let home = gtk4::Label::new(Some("Welcome to Wayterm"));
        notebook.append_page(&home, Some(&gtk4::Label::new(Some("Home"))));
        auto_hide_home(&notebook, &home);
        tabs::bar::install(&notebook, &store);

        appearance::track(&notebook);
        translucency::install();
        settings::general::apply(&store);
        sftp_sidebar::save_columns_with({
            let store = store.clone();
            move |columns| {
                let shown = columns.to_setting();
                if let Err(err) = store.set_setting(sftp_sidebar::SFTP_COLUMNS_SETTING, &shown) {
                    tracing::warn!(
                        key = %sftp_sidebar::SFTP_COLUMNS_SETTING,
                        error = %err,
                        "failed to save setting"
                    );
                }
            }
        });

        let session_tree = {
            let (store, notebook) = (store.clone(), notebook.clone());
            SessionTree::new(store.clone(), move |id| match store.get_session(id) {
                Ok(config) => {
                    SessionTab::open(&notebook, &config, &store);
                }
                Err(err) => tracing::warn!(session = id, error = %err, "failed to load session"),
            })
        };
        session_tree.refresh();
        let macros = MacrosPanel::new(store.clone(), &notebook);
        let dock = SideDock::new(&session_tree.widget(), macros.widget(), &notebook);

        let paned = gtk4::Paned::new(gtk4::Orientation::Horizontal);
        paned.set_position(DOCK_PANEL_WIDTH);
        paned.set_start_child(Some(dock.panel()));
        paned.set_end_child(Some(&notebook));
        paned.set_vexpand(true);
        paned.set_hexpand(true);
        // The strip stays outside the paned, so dragging the panel shut
        // never hides the tabs.
        let separator = gtk4::Separator::new(gtk4::Orientation::Vertical);
        let body = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        body.append(&chrome(
            gtk4::Orientation::Horizontal,
            &[dock.strip(), separator.upcast_ref()],
        ));
        body.append(&paned);

        let status_bar = Rc::new(StatusBar::new());
        let router = Rc::new(RefCell::new(StatusRouter {
            notebook: notebook.clone(),
            status_bar: status_bar.clone(),
            last: None,
            monitor: None,
        }));
        let for_items = Rc::downgrade(&router);
        on_items_changed(move || {
            let Some(router) = for_items.upgrade() else {
                return false;
            };
            router.borrow_mut().items_changed();
            true
        });
        let for_switch = router.clone();
        notebook.connect_switch_page(move |_, page, _| {
            let status = SessionTab::page_status(page).unwrap_or_default();
            for_switch.borrow_mut().show(page, status);
        });

        let tunnels_button = gtk4::Button::with_label("Tunnels…");
        tunnels_button.set_action_name(Some("win.tunnels"));
        tunnels_button.set_tooltip_text(Some(
            "View and edit this session's port forwards (live status when connected)",
        ));
        let settings_button = gtk4::Button::with_label("Settings");
        settings_button.set_action_name(Some("win.settings"));
        let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        header.set_halign(gtk4::Align::End);
        header.set_margin_top(4);
        header.set_margin_bottom(4);
        header.set_margin_end(8);
        header.append(&tunnels_button);
        header.append(&settings_button);
        dock.panel().add_css_class(CHROME_CLASS);

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.append(&chrome(gtk4::Orientation::Vertical, &[header.upcast_ref()]));
        root.append(&body);
        root.append(&chrome(gtk4::Orientation::Vertical, &[status_bar.widget()]));

        let window = gtk4::ApplicationWindow::builder()
            .application(app)
            .title("Wayterm")
            .default_width(1200)
            .default_height(800)
            .child(&root)
            .build();
        set_data(&window, STATUS_ROUTER_KEY, router);
        set_data(
            &window,
            SUPERVISOR_KEY,
            Arc::new(ConnectionSupervisor::<SshConnection>::new()),
        );

        install_toggle_sftp(&window, &notebook, &dock);
        install_tunnels_action(&window, &notebook, &store);
        let for_switched = session_tree.clone();
        key_setup::install_action(&window, &store, move || for_switched.refresh());
        terminal_actions::install(&window, &notebook);
        tabs::actions::install(&window, &notebook, home.upcast_ref(), &store);
        install_view_actions(&window, &notebook, &dock, &session_tree);
        let for_actions = notebook.clone();
        tabs::resilience::install_connection_actions(&window, move || {
            crate::ui::tabs::current_tab_id(&for_actions)
        });
        // Every chord comes from the engine (doc 11 §Dispatch), checked
        // against its context at each key press. Terminal shortcuts fire
        // whenever the current tab has a terminal, unless the user is
        // typing elsewhere.
        let for_terminal = notebook.clone();
        let unhandled = hotkeys.borrow_mut().install(
            &window,
            vec![
                ContextHost::new(ActionContext::Terminal, move || {
                    SessionTab::active_terminal(&for_terminal).is_some()
                        && !focus_owns_keys(&for_terminal)
                }),
                ContextHost::focus_within(ActionContext::SessionTree, &session_tree.widget()),
                ContextHost::focus_within(ActionContext::Sftp, dock.sftp_panel()),
            ],
        );
        if !unhandled.is_empty() {
            tracing::warn!(
                actions = %unhandled.join(", "),
                "shortcuts with no action behind them"
            );
        }

        // Settings on one of its pages, in the window already open if there is
        // one; an import there refreshes the tree.
        let show_settings = {
            let (store, parent) = (store.clone(), window.clone());
            let tree = session_tree.clone();
            let on_import: Rc<dyn Fn()> = Rc::new(move || tree.refresh());
            let open = gtk4::glib::WeakRef::new();
            move |page: &str| {
                settings::show_settings(
                    &open,
                    hotkeys.clone(),
                    store.clone(),
                    on_import.clone(),
                    page,
                    Some(parent.upcast_ref()),
                );
            }
        };
        let show_settings = Rc::new(show_settings);
        let open_settings = gio::SimpleAction::new("settings", None);
        let for_action = show_settings.clone();
        open_settings.connect_activate(move |_, _| for_action(settings::GENERAL_PAGE));
        window.add_action(&open_settings);

        // Restore before watching, so the restored tabs are not re-saved as
        // a burst of user actions. The window keeps the watcher alive, and
        // writes the final state as it closes. Quit, from the tray or a
        // relaunch, closes no window: the shutdown writes it then.
        let tabs = TabPersistence::new(notebook.clone(), home.upcast(), store.clone());
        tabs.restore();
        tabs.install();
        set_data(&window, TAB_PERSISTENCE_KEY, tabs.clone());
        window.connect_close_request(move |_| {
            tabs.flush();
            gtk4::glib::Propagation::Proceed
        });
        app.connect_shutdown(flush_tabs);

        window.present();
        // After presenting, so the offer opens over a visible window.
        if settings::backup::take_first_run_offer(&store) {
            show_settings(settings::BACKUP_PAGE);
        }
        Self { window }
    }

    pub fn window(&self) -> &gtk4::ApplicationWindow {
        &self.window
    }
}

/// Save the open tabs of each window `app` still has, at once. A window that
/// was closed is no longer one of them; it saved its tabs as it closed.
fn flush_tabs(app: &gtk4::Application) {
    for window in app.windows() {
        if let Some(tabs) = data::<Rc<TabPersistence>>(&window, TAB_PERSISTENCE_KEY) {
            tabs.flush();
        }
    }
}

/// Show the Home tab only while it is the notebook's sole page, so it
/// takes no tab-bar space next to open sessions. The page stays in the
/// notebook (hidden, not removed), keeping page indices stable for tab
/// restore.
fn auto_hide_home(notebook: &gtk4::Notebook, home: &gtk4::Label) {
    let sync = {
        let home = home.clone();
        move |notebook: &gtk4::Notebook| {
            let alone = notebook.n_pages() <= 1;
            home.set_visible(alone);
            if alone {
                notebook.set_current_page(Some(0));
            }
        }
    };
    let for_added = sync.clone();
    notebook.connect_page_added(move |notebook, _, _| {
        // Only hides here: the new tab is about to be focused by its opener.
        if notebook.n_pages() > 1 {
            for_added(notebook);
        }
    });
    notebook.connect_page_removed(move |notebook, _, _| sync(notebook));
}

/// `win.tunnels`: the current session tab's Tunnels dialog, live when the
/// tab's forward engine is armed, offline otherwise. It is on only while the
/// current tab is an SSH session from the store, the one kind whose rules
/// ever start. OK saves the rules to the session row.
fn install_tunnels_action(
    window: &gtk4::ApplicationWindow,
    notebook: &gtk4::Notebook,
    store: &Rc<SessionStore>,
) {
    // The stored session a tab shows, if its forward rules can start.
    let forwarding = {
        let store = store.clone();
        move |id: Option<i64>| {
            let config = store.get_session(id?).ok()?;
            (config.session_type == crate::store::model::SessionType::SSH).then_some(config)
        }
    };
    let action = gio::SimpleAction::new(tunnels::TUNNELS_ACTION, None);
    action.set_enabled(forwarding(tabs::current_session_id(notebook)).is_some());
    notebook.connect_switch_page({
        let (action, forwarding) = (action.clone(), forwarding.clone());
        // The notebook still reads as on the old page here.
        move |_, page, _| action.set_enabled(forwarding(tabs::session_id_of(page)).is_some())
    });
    let (notebook, store, parent) = (notebook.clone(), store.clone(), window.clone());
    action.connect_activate(move |action, _| {
        let Some(config) = forwarding(tabs::current_session_id(&notebook)) else {
            // The row has gone, or changed type, since the tab was shown.
            action.set_enabled(false);
            return;
        };
        let source = SessionTab::current_forward_source(&notebook);
        let dialog = tunnels::TunnelsDialog::new(parent.upcast_ref(), &config, source);
        let store = store.clone();
        dialog.run(move |rules| {
            let mut config = config.clone();
            config.forward_rules = (!rules.is_empty()).then_some(rules);
            store.update_session(&config).map_err(|err| {
                tracing::warn!(error = %err, "failed to save tunnel rules");
                err.to_string()
            })
        });
    });
    window.add_action(&action);
}

/// The window actions for the view, the session tree and the SFTP sidebar
/// (doc 11 §Handlers). Session-tree and SFTP actions act on what their
/// panel shows; the engine fires them only while focus is in that panel.
fn install_view_actions(
    window: &gtk4::ApplicationWindow,
    notebook: &gtk4::Notebook,
    dock: &SideDock,
    tree: &SessionTree,
) {
    let add = |id: &str, run: Box<dyn Fn()>| {
        let action = gio::SimpleAction::new(id, None);
        action.connect_activate(move |_, _| run());
        window.add_action(&action);
    };

    let weak = window.downgrade();
    add(
        "toggle_fullscreen",
        Box::new(move || {
            if let Some(window) = weak.upgrade() {
                window.set_fullscreened(!window.is_fullscreen());
            }
        }),
    );
    let (for_toggle, for_focus, notebook_for_toggle) =
        (dock.clone(), tree.clone(), notebook.clone());
    add(
        "toggle_session_tree",
        Box::new(move || {
            if for_toggle.toggle_sessions() {
                for_focus.focus();
            } else if let Some(terminal) = SessionTab::active_terminal(&notebook_for_toggle) {
                // The hidden panel took focus with it.
                terminal.widget().grab_focus();
            }
        }),
    );

    tree.install_actions(window);

    for (id, button) in SFTP_ACTIONS {
        let notebook = notebook.clone();
        add(
            id,
            Box::new(move || {
                let sidebar = current_page(&notebook)
                    .as_ref()
                    .and_then(SessionTab::sidebar_for_page);
                if let Some(sidebar) = sidebar {
                    sidebar.press(button);
                }
            }),
        );
    }
}

/// `toggle_sftp` (doc 07) switches the dock to the SFTP panel, or back
/// from it, and is disabled on pages without a sidebar — which is how
/// non-SSH tabs hide the toggle. Its chord is the hotkey engine's.
fn install_toggle_sftp(
    window: &gtk4::ApplicationWindow,
    notebook: &gtk4::Notebook,
    dock: &SideDock,
) {
    let action = gio::SimpleAction::new(TOGGLE_SFTP_ACTION, None);
    let dock = dock.clone();
    action.connect_activate(move |_, _| dock.toggle_sftp());
    let for_state = action.clone();
    notebook.connect_switch_page(move |_, page, _| {
        for_state.set_enabled(SessionTab::sidebar_for_page(page).is_some());
    });
    action.set_enabled(false);
    window.add_action(&action);
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(super) mod gtk_tests {
    use std::time::{Duration, Instant};

    use gtk4::glib;

    use super::*;
    use crate::hotkeys::DEFAULT_ACTIONS;
    use crate::ui::dialogs::host_picker::LOCAL_SHELL_ID;
    use crate::ui::tabs::current_session_id;
    use crate::ui::tabs::state::TabState;

    /// The first `T` at or below `widget`, depth first.
    fn find<T: IsA<gtk4::Widget>>(widget: &gtk4::Widget) -> Option<T> {
        if let Some(found) = widget.downcast_ref::<T>() {
            return Some(found.clone());
        }
        let mut child = widget.first_child();
        while let Some(node) = child {
            if let Some(found) = find(&node) {
                return Some(found);
            }
            child = node.next_sibling();
        }
        None
    }

    fn toplevel(title: &str) -> Option<gtk4::Window> {
        gtk4::Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<gtk4::Window>().ok())
            .find(|w| w.is_visible() && w.title().as_deref() == Some(title))
    }

    /// The status bar's shown segments, e.g. "Connected | /bin/sh | …".
    fn status_text(window: &gtk4::ApplicationWindow) -> String {
        let bar = window
            .child()
            .and_then(|root| root.last_child())
            .and_then(|row| row.first_child())
            .expect("the status bar");
        let children = |widget: &gtk4::Widget| {
            std::iter::successors(widget.first_child(), |child| child.next_sibling())
        };
        children(&bar)
            .filter(|segment| segment.is_visible())
            .flat_map(|segment| children(&segment).collect::<Vec<_>>())
            .filter_map(|part| part.downcast::<gtk4::Label>().ok())
            .map(|label| label.text().to_string())
            .filter(|text| text != "●")
            .collect::<Vec<_>>()
            .join(" | ")
    }

    fn spin_until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out: {what}");
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// With only Home open, no tab switch has happened yet; a change of the
    /// shown items still reaches the bar.
    pub(in crate::ui) fn items_reach_the_bar_before_any_switch() {
        use crate::ui::status_bar::{Item, Items, install_items};
        let app = gtk4::Application::new(
            Some("com.alex-eckstein.wayterm.home-test"),
            gio::ApplicationFlags::NON_UNIQUE,
        );
        app.register(None::<&gio::Cancellable>).expect("register");
        let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
        store
            .set_setting(settings::backup::IMPORT_OFFERED_KEY, "1")
            .unwrap();
        let main = MainWindow::new(&app, store, Rc::new(RefCell::new(HotkeyEngine::new())));
        let window = main.window().clone();
        assert_eq!(status_text(&window), "Disconnected");
        install_items(Items::ALL.with(Item::State, false));
        assert_eq!(status_text(&window), "");
        install_items(Items::ALL);
        assert_eq!(status_text(&window), "Disconnected");
        window.destroy();
    }

    /// Only a VNC tab to another machine carries the mark, and it comes and
    /// goes with the tab. The sessions have no host, so nothing is dialled;
    /// the test publishes the endpoints itself.
    pub(in crate::ui) fn the_unencrypted_mark_follows_the_tab() {
        use crate::store::model::{SessionConfig, SessionType};
        use crate::ui::tabs::publish_status;
        let app = gtk4::Application::new(
            Some("com.alex-eckstein.wayterm.mark-test"),
            gio::ApplicationFlags::NON_UNIQUE,
        );
        app.register(None::<&gio::Cancellable>).expect("register");
        let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
        store
            .set_setting(settings::backup::IMPORT_OFFERED_KEY, "1")
            .unwrap();
        let main = MainWindow::new(
            &app,
            store.clone(),
            Rc::new(RefCell::new(HotkeyEngine::new())),
        );
        let window = main.window().clone();
        let notebook = find::<gtk4::Notebook>(window.upcast_ref()).expect("the notebook");
        for (session_type, host, port) in [
            (SessionType::VNC, "192.0.2.10", 5900),
            (SessionType::VNC, "127.0.0.1", 5900),
            (SessionType::RDP, "192.0.2.10", 3389),
        ] {
            let session = SessionConfig {
                name: host.into(),
                session_type,
                ..Default::default()
            };
            SessionTab::open(&notebook, &session, &store);
            let page = current_page(&notebook).expect("the new tab");
            publish_status(&page, TransportState::Connected, host, port);
        }
        let marked = |page: u32| {
            notebook.set_current_page(Some(page));
            status_text(&window).contains("Unencrypted")
        };
        for (page, expected) in [(0, false), (1, true), (2, false), (1, true), (3, false)] {
            assert_eq!(marked(page), expected, "page {page}");
        }
        assert!(marked(1));
        assert!(status_text(&window).starts_with("Connected | 192.0.2.10:5900 | Unencrypted"));
        window.destroy();
    }

    /// A tab opened just before the application ends is in the saved list,
    /// however it ends: the tray's Quit, which closes no window, or closing
    /// the window, after which the shutdown leaves the list alone.
    pub(in crate::ui) fn the_tabs_are_saved_however_the_app_ends() {
        use crate::store::model::{SessionConfig, SessionType};
        use crate::ui::tray::{TrayAction, handle_app_action};
        let quit: fn(&gtk4::Application) = |app| handle_app_action(app, TrayAction::Quit);
        let close: fn(&gtk4::Application) = |app| app.active_window().expect("window").close();
        for (name, end) in [("quit-test", quit), ("close-test", close)] {
            let app = gtk4::Application::new(
                Some(&format!("com.alex-eckstein.wayterm.{name}")),
                gio::ApplicationFlags::NON_UNIQUE,
            );
            let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
            store
                .set_setting(settings::backup::IMPORT_OFFERED_KEY, "1")
                .unwrap();
            let for_activate = store.clone();
            app.connect_activate(move |app| {
                let hotkeys = Rc::new(RefCell::new(HotkeyEngine::new()));
                let main = MainWindow::new(app, for_activate.clone(), hotkeys);
                let notebook =
                    find::<gtk4::Notebook>(main.window().upcast_ref()).expect("notebook");
                // No host, so nothing is dialled.
                let session = SessionConfig {
                    name: "box".into(),
                    session_type: SessionType::VNC,
                    ..Default::default()
                };
                SessionTab::open(&notebook, &session, &for_activate);
                // At once, well inside the save's quiet time.
                let app = app.clone();
                glib::idle_add_local_once(move || end(&app));
            });
            app.run_with_args::<&str>(&[]);
            let saved = store.load_open_tabs().expect("saved tabs");
            let labels: Vec<_> = saved.iter().map(|tab| tab.label.as_str()).collect();
            assert_eq!(labels, ["box"], "{name}");
            for window in app.windows() {
                window.destroy();
            }
        }
    }

    /// Every action in doc 11's table has a window action behind it and a
    /// shortcut in the window's dispatcher; the tab actions move between
    /// tabs; terminal shortcuts keep firing with focus off the terminal;
    /// the tab bar's "+" opens a local shell; and a local-shell tab
    /// restores as one.
    pub(in crate::ui) fn every_shortcut_has_an_action() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _entered = runtime.enter();
        let app = gtk4::Application::new(
            Some("com.alex-eckstein.wayterm.window-test"),
            gio::ApplicationFlags::NON_UNIQUE,
        );
        app.register(None::<&gio::Cancellable>).expect("register");
        let store = Rc::new(SessionStore::in_memory().expect("in-memory store"));
        store
            .set_setting(tabs::resilience::CONFIRM_CLOSE_SETTING, "0")
            .unwrap();
        store
            .set_setting(settings::backup::IMPORT_OFFERED_KEY, "1")
            .unwrap();
        store
            .save_open_tabs(&[TabState::session(LOCAL_SHELL_ID, "Local shell", 0, 0)])
            .unwrap();
        store
            .insert_session(&crate::store::model::SessionConfig {
                name: "box".into(),
                session_type: crate::store::model::SessionType::LocalShell,
                local_shell: Some("/bin/sh".into()),
                ..Default::default()
            })
            .unwrap();

        let main = MainWindow::new(&app, store, Rc::new(RefCell::new(HotkeyEngine::new())));
        let window = main.window().clone();
        let act = |id: &str| gio::prelude::ActionGroupExt::activate_action(&window, id, None);
        for default in DEFAULT_ACTIONS {
            assert!(
                window.has_action(default.id),
                "{} has no action",
                default.id
            );
        }
        let dispatcher = (0..window.observe_controllers().n_items())
            .filter_map(|i| window.observe_controllers().item(i))
            .filter_map(|c| c.downcast::<gtk4::ShortcutController>().ok())
            .find(|c| c.name().as_deref() == Some(crate::hotkeys::engine::DISPATCHER_NAME))
            .expect("the dispatcher");
        assert_eq!(dispatcher.n_items() as usize, DEFAULT_ACTIONS.len());
        let shortcut_for = |accel: &str| {
            let (key, mods) = gtk4::accelerator_parse(accel).unwrap();
            let accel = gtk4::accelerator_name(key, mods).to_string();
            (0..dispatcher.n_items())
                .filter_map(|i| dispatcher.item(i).and_downcast::<gtk4::Shortcut>())
                .find(|s| s.trigger().is_some_and(|t| t.to_str() == accel))
                .expect("a shortcut for the chord")
        };
        let fires = |accel: &str| {
            shortcut_for(accel).action().unwrap().activate(
                gtk4::ShortcutActionFlags::empty(),
                &window,
                None::<&glib::Variant>,
            )
        };

        // The saved local shell came back as a local shell, not detached.
        let notebook = find::<gtk4::Notebook>(window.upcast_ref()).expect("the notebook");
        assert_eq!(notebook.n_pages(), 2, "Home and the restored tab");
        assert_eq!(current_session_id(&notebook), Some(LOCAL_SHELL_ID));

        // New Tab: the picker, and its first row opens another local shell.
        act("new_tab");
        let picker = toplevel("New Tab").expect("the host picker");
        let list = find::<gtk4::ListBox>(picker.upcast_ref()).expect("the host list");
        list.row_at_index(0).expect("local shell").emit_activate();
        assert_eq!(notebook.n_pages(), 3);
        assert_eq!(notebook.current_page(), Some(2));

        // Next/previous wrap round the two tabs; Home is never one of them.
        act("goto_tab_1");
        assert_eq!(notebook.current_page(), Some(1));
        act("next_tab");
        assert_eq!(notebook.current_page(), Some(2));
        act("next_tab");
        assert_eq!(notebook.current_page(), Some(1), "wraps");
        act("prev_tab");
        assert_eq!(notebook.current_page(), Some(2), "wraps back");
        act("goto_tab_3");
        assert_eq!(notebook.current_page(), Some(2), "no third tab");

        // Terminal shortcuts fire with focus anywhere but a text field:
        // the bug was copy/paste dying once a click moved focus off VTE.
        spin_until("the local shell connects", || {
            SessionTab::active_terminal(&notebook).is_some()
        });
        let terminal = SessionTab::active_terminal(&notebook).unwrap().widget();
        terminal.grab_focus();
        assert!(fires("<Control><Shift>c"), "copy, terminal focused");
        assert!(!fires("Delete"), "a session-tree chord, focus elsewhere");
        notebook.grab_focus();
        assert!(
            fires("<Control><Shift>c"),
            "copy after clicking the tab bar"
        );
        let tree = find::<gtk4::ListView>(window.upcast_ref()).expect("the tree");
        tree.grab_focus();
        assert!(fires("<Control><Shift>c"), "copy with the tree focused");
        // With no row selected the row actions are off, so their keys reach
        // the list (Return activates its focused row); selected, Return is
        // connect_session.
        assert!(!fires("<Control>e"), "edit with nothing selected");
        assert!(!fires("Return"), "Return with nothing selected");
        tree.model()
            .and_downcast::<gtk4::SingleSelection>()
            .expect("the tree's selection")
            .set_selected(0);
        assert!(fires("Return"), "connect_session on the selected row");
        assert_eq!(notebook.n_pages(), 4, "the session opened a tab");

        // Rename prompts for the current tab (closed by a timer: the prompt
        // runs its own loop).
        glib::timeout_add_local_once(Duration::from_millis(50), || {
            if let Some(prompt) = toplevel("Rename Tab") {
                prompt.close();
            }
        });
        act("rename_tab");

        // Toggle Session Tree hides the dock's panel, then brings it back.
        let panel = find::<gtk4::Paned>(window.upcast_ref())
            .and_then(|paned| paned.start_child())
            .expect("the dock panel");
        assert!(panel.is_visible());
        act("toggle_session_tree");
        assert!(!panel.is_visible());
        act("toggle_session_tree");
        assert!(panel.is_visible());

        // The tab bar's "+" opens a local shell straight away, no picker.
        notebook
            .action_widget(gtk4::PackType::End)
            .and_then(|end| find::<gtk4::Button>(&end))
            .expect("the + button")
            .emit_clicked();
        assert_eq!(notebook.n_pages(), 5);
        assert_eq!(notebook.current_page(), Some(4));
        assert_eq!(current_session_id(&notebook), Some(LOCAL_SHELL_ID));
        assert!(toplevel("New Tab").is_none(), "the picker stays shut");

        // The status bar follows the current tab. Close Tab closes tabs,
        // never Home, and with no tabs left the status bar reads
        // Disconnected again.
        spin_until("the new shell shows as connected", || {
            status_text(&window).starts_with("Connected")
        });
        act("goto_tab_3");
        spin_until("the box session's shell shows", || {
            status_text(&window).starts_with("Connected | /bin/sh")
        });
        // A change of the shown items reaches the bar at once.
        use crate::ui::status_bar::{Item, Items, install_items};
        install_items(Items::ALL.with(Item::Endpoint, false));
        assert!(!status_text(&window).contains("/bin/sh"));
        install_items(Items::ALL);
        assert!(status_text(&window).starts_with("Connected | /bin/sh"));
        for _ in 0..4 {
            act("close_tab");
        }
        assert_eq!(notebook.n_pages(), 1);
        assert_eq!(status_text(&window), "Disconnected");
        act("close_tab");
        assert_eq!(notebook.n_pages(), 1, "Home stays");

        for _ in 0..20 {
            glib::MainContext::default().iteration(false);
        }
        window.destroy();
        // Leave the process-wide settings as the other widget tests expect.
        tabs::resilience::install_settings(true, true);
    }
}
