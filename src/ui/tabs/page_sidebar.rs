//! A page's SFTP sidebar and following the shell's working directory
//! (doc 07): the sidebar belongs to the page, on SSH and local-shell tabs
//! alike, and stays with the page across dials.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gtk4::glib;
use gtk4::prelude::*;

use super::SessionTab;
use crate::terminal::widget;
use crate::ui::panels::sftp_sidebar::{self, DirectoryFollower, SftpSidebar};
use crate::ui::panels::side_dock;
use crate::ui::widgets::{data, data_or_default};

/// Page data key: the page's [`PageSidebar`].
const SIDEBAR_KEY: &str = "wayterm-page-sidebar";

/// After Enter, how long the terminal must stay quiet before the SFTP
/// sidebar asks where the shell is (doc 07 §Following the shell).
const PROBE_QUIET: Duration = Duration::from_millis(300);

/// What an SSH or local-shell page keeps for its sidebar beside its
/// [`PageState`](super::PageState): the sidebar, and whether it holds the
/// connection (or, on a local page, browses for a running shell). Main
/// thread only.
#[derive(Default)]
struct PageSidebar {
    sidebar: RefCell<Option<SftpSidebar>>,
    attached: Cell<bool>,
}

/// `page`'s sidebar state, created on first use.
fn sidebar_state(page: &gtk4::Widget) -> Rc<PageSidebar> {
    data_or_default(page, SIDEBAR_KEY)
}

/// `page`'s sidebar state, if it has any.
fn existing_sidebar_state(page: &gtk4::Widget) -> Option<Rc<PageSidebar>> {
    data(page, SIDEBAR_KEY)
}

/// `page`'s sidebar, if it is an SSH or local-shell page.
pub(super) fn sidebar_of(page: &gtk4::Widget) -> Option<SftpSidebar> {
    existing_sidebar_state(page)?.sidebar.borrow().clone()
}

/// [`SessionTab::set_sidebar_for_page`](super::SessionTab::set_sidebar_for_page).
pub(super) fn set_sidebar(page: &gtk4::Widget, sidebar: SftpSidebar) {
    sidebar_state(page).sidebar.replace(Some(sidebar));
}

/// A new page's sidebar: an SSH page's hidden while `sftp_on_connect` is
/// off, a `local` page's until the SFTP panel first shows it.
pub(super) fn install_sidebar(page: &gtk4::Widget, local: bool) {
    let sidebar = if local {
        SftpSidebar::local(false)
    } else if sftp_sidebar::open_on_connect() {
        SftpSidebar::new()
    } else {
        SftpSidebar::hidden()
    };
    set_sidebar(page, sidebar);
}

/// End the sidebar's SFTP task, cancelling its transfers (or drop the
/// connection it keeps for its first show), and swap in a fresh sidebar
/// that keeps the old one's shown and following state, and the files it
/// has open in editors (doc 07 §Opening files).
pub(super) fn release_sidebar(notebook: &gtk4::Notebook, page: &gtk4::Widget) {
    let Some(ps) = existing_sidebar_state(page) else {
        return;
    };
    if !ps.attached.replace(false) {
        return;
    }
    let Some(old) = sidebar_of(page) else {
        return;
    };
    let sidebar = if old.is_local() {
        SftpSidebar::local(old.is_shown())
    } else if old.is_shown() {
        SftpSidebar::new()
    } else {
        SftpSidebar::hidden()
    };
    sidebar.adopt_open_files(&old);
    old.detach();
    sidebar.set_following(old.is_following());
    SessionTab::set_sidebar_for_page(page, sidebar);
    side_dock::sidebar_replaced(notebook);
}

/// The page is closing: end its sidebar's SFTP task now, as a transfer
/// still running would otherwise keep it, and its connection, going.
pub(super) fn detach_sidebar(page: &gtk4::Widget) {
    if let Some(sidebar) = sidebar_of(page) {
        sidebar.detach();
    }
}

/// `page`'s sidebar now browses for the connected session, until
/// [`release_sidebar`] lets it go.
pub(super) fn mark_sidebar_attached(page: &gtk4::Widget) {
    sidebar_state(page).attached.set(true);
}

/// Keep the page's SFTP sidebar on the shell's working directory (doc 07
/// §Following the shell): the terminal's OSC 7 reports, and after each
/// command — Enter, then [`PROBE_QUIET`] without output — a probe. The tab
/// connects to the widget, past the backend trait ([`widget`]). The sidebar
/// is looked up each time, since a redial replaces it. A local page takes
/// reports from this machine only.
pub(super) fn follow_terminal_directory(page: &gtk4::Widget, terminal: &gtk4::Widget) {
    let (for_report, for_command) = (page.downgrade(), page.downgrade());
    let follower = if sidebar_of(page).is_some_and(|sidebar| sidebar.is_local()) {
        DirectoryFollower::local(&glib::host_name())
    } else {
        DirectoryFollower::default()
    };
    let shell = Rc::new(ShellWatch::new(
        PROBE_QUIET,
        follower,
        move |path| {
            if let Some(sidebar) = for_report.upgrade().and_then(|page| sidebar_of(&page)) {
                sidebar.follow_shell(path);
            }
        },
        move || {
            if let Some(sidebar) = for_command.upgrade().and_then(|page| sidebar_of(&page)) {
                sidebar.probe_shell();
            }
        },
    ));
    let (reports, inputs, outputs) = (shell.clone(), shell.clone(), shell.clone());
    widget::connect_directory(terminal, move |uri| reports.reported(uri));
    widget::connect_input(terminal, move |data| inputs.input(data));
    widget::connect_output(terminal, move || outputs.output());
}

/// One terminal's shell, watched for the sidebar: reports go through a
/// [`DirectoryFollower`] to `report`, and each command, Enter and then
/// `quiet` without output, calls `command`.
struct ShellWatch {
    quiet: Duration,
    follower: RefCell<DirectoryFollower>,
    report: Box<dyn Fn(String)>,
    command: Box<dyn Fn()>,
    /// Enter was typed; the output after it starts the quiet wait.
    armed: Cell<bool>,
    pending: RefCell<Option<glib::SourceId>>,
}

impl ShellWatch {
    fn new(
        quiet: Duration,
        follower: DirectoryFollower,
        report: impl Fn(String) + 'static,
        command: impl Fn() + 'static,
    ) -> Self {
        Self {
            quiet,
            follower: RefCell::new(follower),
            report: Box::new(report),
            command: Box::new(command),
            armed: Cell::new(false),
            pending: RefCell::default(),
        }
    }

    fn reported(&self, uri: &str) {
        let path = self.follower.borrow_mut().report(uri);
        if let Some(path) = path {
            (self.report)(path);
        }
    }

    fn input(&self, data: &[u8]) {
        if data.iter().any(|byte| matches!(byte, b'\r' | b'\n')) {
            self.armed.set(true);
        }
    }

    fn output(self: &Rc<Self>) {
        if !self.armed.get() {
            return;
        }
        if let Some(pending) = self.pending.take() {
            pending.remove();
        }
        let watch = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(self.quiet, move || {
            let Some(watch) = watch.upgrade() else {
                return;
            };
            // A fired source must not be removed again.
            watch.pending.take();
            watch.armed.set(false);
            (watch.command)();
        });
        *self.pending.borrow_mut() = Some(source);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::ui::dialogs::auth::tests::acquire_default_ctx;

    #[test]
    fn a_command_is_probed_once_its_output_goes_quiet() {
        let _owned = acquire_default_ctx();
        let ctx = glib::MainContext::default();
        let quiet = Duration::from_millis(10);
        let spin = |until: &dyn Fn() -> bool, limit: Duration| {
            let end = Instant::now() + limit;
            while !until() && Instant::now() < end {
                ctx.iteration(false);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let probes = Rc::new(Cell::new(0));
        let count = Rc::clone(&probes);
        let shell = Rc::new(ShellWatch::new(
            quiet,
            DirectoryFollower::default(),
            |_| {},
            move || count.set(count.get() + 1),
        ));

        shell.input(b"cd /tmp");
        shell.output();
        spin(&|| false, quiet * 5);
        assert_eq!(probes.get(), 0, "no Enter, no command");

        shell.input(b"\r");
        shell.output();
        shell.output();
        spin(&|| probes.get() > 0, Duration::from_secs(2));
        assert_eq!(probes.get(), 1);

        shell.output();
        spin(&|| false, quiet * 5);
        assert_eq!(probes.get(), 1, "output after the probe is no new command");
    }
}
