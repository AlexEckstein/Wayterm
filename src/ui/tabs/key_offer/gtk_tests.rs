//! Widget checks; they need a display and run from `ui::gtk_tests`.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use gtk4::gio;
use vte4::prelude::*;

use super::*;
use crate::hotkeys::dispatch::focus_within;
use crate::macros::InputTap;
use crate::terminal::create_terminal;
use crate::transport::types::{TransportEvent, TransportState};
use crate::ui::tabs::terminal::{finish_connect, focus_after_connect, page_events};
use crate::ui::tabs::{SessionTab, page_content, set_terminal_area, start_connect};

const BUTTONS: [&str; 3] = ["Set Up…", "Not Now", "Don't Offer Again"];

fn spin_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn settle() {
    for _ in 0..50 {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A window with a text field beside the tabs, as the session tree is, and
/// a stand-in for the key setup dialog that keeps the ids it is opened for.
struct Fixture {
    window: gtk4::ApplicationWindow,
    notebook: gtk4::Notebook,
    tree: gtk4::Entry,
    store: Rc<SessionStore>,
    opened: Rc<RefCell<Vec<i64>>>,
}

impl Fixture {
    fn new() -> Self {
        let notebook = gtk4::Notebook::new();
        let tree = gtk4::Entry::new();
        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        root.append(&tree);
        root.append(&notebook);
        let window = gtk4::ApplicationWindow::builder()
            .default_width(900)
            .default_height(500)
            .child(&root)
            .build();
        let opened: Rc<RefCell<Vec<i64>>> = Rc::default();
        let action = gio::SimpleAction::new(KEY_SETUP_ACTION, Some(glib::VariantTy::INT64));
        let sink = opened.clone();
        action.connect_activate(move |_, id| {
            sink.borrow_mut()
                .push(id.and_then(|id| id.get()).expect("a session id"));
        });
        window.add_action(&action);
        window.present();
        Self {
            window,
            notebook,
            tree,
            store: Rc::new(SessionStore::in_memory().expect("in-memory store")),
            opened,
        }
    }

    fn saved_session(&self, name: &str) -> SessionConfig {
        let id = self
            .store
            .insert_session(&SessionConfig {
                name: name.into(),
                ..Default::default()
            })
            .expect("insert");
        self.store.get_session(id).expect("the row")
    }

    /// A tab of `session` whose first connect just finished.
    fn connected_tab(&self, session: &SessionConfig) -> Tab {
        let page = page_content(&Rc::new(session.clone()));
        let _ = state(&page).store.set(self.store.clone());
        self.notebook.append_page(&page, None::<&gtk4::Widget>);
        state(&page).newly_opened.set(true);
        self.reconnect(&page, session)
    }

    /// Put a new terminal on `page`, as a connect does.
    fn reconnect(&self, page: &gtk4::Widget, session: &SessionConfig) -> Tab {
        let handle = create_terminal();
        let backend = handle.backend.clone();
        let (_, tap) = InputTap::wrap(handle, &glib::MainContext::default());
        let terminal = backend.widget();
        let area = terminal_area(&self.notebook, page, session, &terminal);
        set_terminal_area(page, &area);
        SessionTab::set_terminal_for_page(page, backend, tap);
        Tab {
            page: page.clone(),
            terminal,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.window.destroy();
    }
}

struct Tab {
    page: gtk4::Widget,
    terminal: gtk4::Widget,
}

impl Tab {
    fn button(&self, label: &str) -> gtk4::Button {
        buttons(&self.page)
            .into_iter()
            .find(|button| button.label().as_deref() == Some(label))
            .unwrap_or_else(|| panic!("no {label} button"))
    }

    fn rows(&self) -> i64 {
        self.terminal
            .downcast_ref::<vte4::Terminal>()
            .expect("a VTE terminal")
            .row_count()
    }
}

/// Every button on `widget`: an offered page's are the bar's.
fn buttons(widget: &gtk4::Widget) -> Vec<gtk4::Button> {
    if let Some(button) = widget.downcast_ref::<gtk4::Button>() {
        return vec![button.clone()];
    }
    std::iter::successors(widget.first_child(), |child| child.next_sibling())
        .flat_map(|child| buttons(&child))
        .collect()
}

fn has_bar(page: &gtk4::Widget) -> bool {
    buttons(page)
        .iter()
        .any(|button| button.label().as_deref() == Some(BUTTONS[0]))
}

/// The bar sits over the terminal and takes its rows from it; neither its
/// arrival nor a click puts the keyboard on it.
pub(in crate::ui) fn the_bar_offers_and_leaves_the_keyboard_alone() {
    let fixture = Fixture::new();
    let tab = fixture.connected_tab(&fixture.saved_session("web"));
    state(&tab.page).focus_on_connect.set(true);
    focus_after_connect(&fixture.notebook, &tab.page);
    spin_until("the terminal's size", || tab.terminal.height() > 0);
    settle();
    let bar_bottom = tab
        .button("Not Now")
        .compute_bounds(&tab.page)
        .map(|bounds| bounds.y() + bounds.height())
        .expect("bounds");
    let terminal_top = tab.terminal.compute_bounds(&tab.page).unwrap().y();
    assert!(terminal_top >= bar_bottom, "the bar covers the terminal");
    assert!(focus_within(&tab.terminal), "the bar took the focus");
    let under_the_bar = tab.rows();

    fixture.tree.grab_focus();
    tab.button("Not Now").emit_clicked();
    assert!(!has_bar(&tab.page));
    assert!(focus_within(&tab.terminal), "a click gives it back");
    spin_until("the terminal grows", || tab.rows() > under_the_bar);
}

/// Set Up… opens the dialog for the session, Not Now keeps that session's
/// answer and Don't Offer Again everyone's.
pub(in crate::ui) fn each_answer_is_kept() {
    let fixture = Fixture::new();
    let (web, db) = (fixture.saved_session("web"), fixture.saved_session("db"));

    let tab = fixture.connected_tab(&web);
    tab.button("Set Up…").emit_clicked();
    assert_eq!(*fixture.opened.borrow(), [web.id]);
    assert!(!has_bar(&tab.page));

    let tab = fixture.connected_tab(&web);
    assert!(has_bar(&tab.page), "opening the setup is no refusal");
    tab.button("Not Now").emit_clicked();
    assert_eq!(declined(&fixture.store), [web.id]);
    assert!(!has_bar(&fixture.connected_tab(&web).page));

    let tab = fixture.connected_tab(&db);
    assert!(has_bar(&tab.page), "another session still offers");
    tab.button("Don't Offer Again").emit_clicked();
    assert!(!fixture.store.flag(KEY_SETUP_OFFER_SETTING));
    assert!(!has_bar(&tab.page));
    assert!(!has_bar(&fixture.connected_tab(&db).page));
    assert_eq!(*fixture.opened.borrow(), [web.id]);
}

/// The connect flow puts the bar on a tab the user opened, on its first
/// connect only; a restored tab and a window without the dialog get none.
pub(in crate::ui) fn only_a_newly_opened_tab_offers_and_only_once() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _entered = runtime.enter();
    let fixture = Fixture::new();
    // With no host the dial ends at once, on the error view.
    let session = fixture.saved_session("web");
    let connects = |page: &gtk4::Widget| {
        let (notebook, session) = (fixture.notebook.clone(), Rc::new(session.clone()));
        let for_connect = page.clone();
        glib::MainContext::default().spawn_local(async move {
            finish_connect(&notebook, &session, &for_connect, None).await;
        });
        // The first poll puts the terminal on the page. With no connection
        // its transport then fails, which shows the error view.
        let is_terminal = |widget: &gtk4::Widget| widget.is::<vte4::Terminal>();
        spin_until("the terminal's page", || {
            page.first_child().is_some_and(|area| {
                is_terminal(&area) || area.last_child().is_some_and(|w| is_terminal(&w))
            })
        });
        let offered = has_bar(page);
        settle();
        assert!(!has_bar(page), "the error view keeps the bar");
        offered
    };

    let opened = SessionTab::open(&fixture.notebook, &session, &fixture.store);
    start_connect(&fixture.notebook, &opened, &Rc::new(session.clone()));
    assert!(connects(&opened), "a retry before the first connect");
    assert!(connects(&opened), "that one failed after the sign-in");
    let session = Rc::new(session.clone());
    let events = page_events(&fixture.notebook, &opened, &session, "web".into(), 22);
    let connected = TransportEvent::StateChanged(TransportState::Connected);
    events.send(connected).expect("the page listens");
    settle();
    assert!(!connects(&opened), "a redial");
    let restored = SessionTab::restore(&fixture.notebook, &session, &fixture.store);
    assert!(!connects(&restored), "a restored tab");

    fixture.window.remove_action(KEY_SETUP_ACTION);
    let opened = SessionTab::open(&fixture.notebook, &session, &fixture.store);
    assert!(!connects(&opened), "nothing to set up with");
}

/// The shell's exit and a lost connection take the bar away and leave the
/// terminal.
pub(in crate::ui) fn the_bar_ends_with_the_connection() {
    let fixture = Fixture::new();
    for event in [TransportEvent::SessionEnded, TransportEvent::ConnectionLost] {
        let session = fixture.saved_session("web");
        let tab = fixture.connected_tab(&session);
        assert!(has_bar(&tab.page));
        let events = page_events(
            &fixture.notebook,
            &tab.page,
            &Rc::new(session),
            "web".into(),
            22,
        );
        events.send(event.clone()).expect("the page listens");
        settle();
        assert!(!has_bar(&tab.page), "{event:?}");
        assert!(tab.terminal.is_ancestor(&tab.page), "{event:?}");
    }
}

/// The text gives way first, then the buttons' own labels.
pub(in crate::ui) fn a_long_name_leaves_the_buttons_in_a_narrow_tab() {
    let fixture = Fixture::new();
    let tab = fixture.connected_tab(&fixture.saved_session(&"long-name-".repeat(40)));
    spin_until("the terminal's size", || tab.terminal.height() > 0);
    let in_reach = |width: i32| {
        BUTTONS.iter().all(|label| {
            let bounds = tab
                .button(label)
                .compute_bounds(&fixture.window)
                .expect("bounds");
            bounds.width() > 0.0 && bounds.x() + bounds.width() <= width as f32
        })
    };
    let full = |label: &str| tab.button(label).width();
    settle();
    assert!(in_reach(fixture.window.width()));
    let widths = BUTTONS.map(full);

    let (needs, ..) = tab.page.measure(gtk4::Orientation::Horizontal, -1);
    assert!(
        needs < widths.iter().sum::<i32>(),
        "the bar holds the tab at {needs} pixels"
    );
    fixture.tree.set_visible(false);
    fixture.window.set_default_size(300, 500);
    spin_until("the narrow window", || {
        tab.page.width() > 0 && tab.page.width() <= 300 && in_reach(fixture.window.width())
    });
}

/// GTK moves the focus of the tab left to whatever takes it on a tab that
/// was never shown, which must not be the bar.
pub(in crate::ui) fn switching_to_the_tab_never_focuses_the_bar() {
    let fixture = Fixture::new();
    let first = fixture.connected_tab(&fixture.saved_session("web"));
    let second = fixture.connected_tab(&fixture.saved_session("db"));
    settle();
    first.terminal.grab_focus();
    assert!(focus_within(&first.terminal));
    fixture.notebook.set_current_page(Some(1));
    settle();
    assert!(has_bar(&second.page));
    for button in buttons(&second.page) {
        assert!(!focus_within(&button), "{:?}", button.label());
    }
}
