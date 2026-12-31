//! Keeping xfreerdp's window on its area for as long as the attempt behind it
//! lives: find it, map and size it with the area, and hand the keyboard back
//! and forth, through the helpers in [`super::x11`]. GTK thread only.

use std::cell::Cell;
use std::os::fd::{AsRawFd, RawFd};
use std::rc::Rc;
use std::time::Duration;

use gtk4::glib;
use gtk4::prelude::*;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use x11rb::rust_connection::RustConnection;

use super::x11::*;

/// Child discovery, and the `ConfigureWindow` fallback.
const CONFIGURE_POLL: Duration = Duration::from_millis(250);
/// X input-focus poll.
const FOCUS_POLL: Duration = Duration::from_millis(150);

/// Start child discovery, visibility, configure, and focus maintenance for
/// our tracked window. `live` says whether the attempt behind it still is:
/// every callback stops itself once it is superseded or its page is gone.
pub(super) fn start_maintenance(
    live: impl Fn() -> bool + Clone + 'static,
    area: &gtk4::DrawingArea,
    conn: RustConnection,
    host: u32,
    container: u32,
) {
    if let Err(err) = watch_clicks(&conn, host) {
        tracing::warn!(error = %err, "clicks on the RDP desktop will not focus it");
    }
    let maintainer = Rc::new(Maintainer {
        gtk_focus: gtk_focus_window(&conn, host),
        conn,
        host,
        container,
        child: Cell::new(0),
        shown: Cell::new(true),
        pointer_inside: Cell::new(false),
    });

    // Follow the area: hide with it, show with it, fit it on resize. A 250 ms
    // poll looks for xfreerdp's window, however late it opens, and catches
    // what the signals miss.
    {
        let maintainer = maintainer.clone();
        area.connect_map(move |area| maintainer.sync(area, true));
    }
    {
        let maintainer = maintainer.clone();
        area.connect_unmap(move |area| maintainer.sync(area, false));
    }
    {
        let maintainer = maintainer.clone();
        area.connect_resize(move |area, _, _| maintainer.sync(area, area.is_mapped()));
    }
    {
        let (live, maintainer, weak_area) = (live.clone(), maintainer.clone(), area.downgrade());
        glib::timeout_add_local(CONFIGURE_POLL, move || {
            let (true, Some(area)) = (live(), weak_area.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            maintainer.discover();
            maintainer.sync(&area, area.is_mapped());
            glib::ControlFlow::Continue
        });
    }

    // Focus: clicks at once, everything else (window activation, a GTK
    // widget taking focus) on the poll. On teardown both stop and focus is
    // left alone.
    let clicks = glib::MainContext::default()
        .spawn_local(follow_clicks(maintainer.clone(), area.downgrade()));
    let weak_area = area.downgrade();
    glib::timeout_add_local(FOCUS_POLL, move || {
        let (true, Some(area)) = (live(), weak_area.upgrade()) else {
            clicks.abort();
            return glib::ControlFlow::Break;
        };
        // Also picks up a click another request on the connection read.
        let _ = maintainer.take_clicks(&area);
        maintainer.sync_focus(&area);
        glib::ControlFlow::Continue
    });
}

/// Act on clicks as the X connection delivers them, until it fails.
async fn follow_clicks(maintainer: Rc<Maintainer>, area: glib::WeakRef<gtk4::DrawingArea>) {
    let socket = XSocket(maintainer.clone());
    // SAFETY: XSocket holds the maintainer, whose connection owns the open
    // socket and is never replaced, so it always reports that same fd.
    let Ok(socket) = (unsafe { AsyncFd::register_with_interest(socket, Interest::READABLE) })
    else {
        return;
    };
    while let Ok(mut ready) = socket.readable().await {
        ready.clear_ready();
        let Some(area) = area.upgrade() else {
            return;
        };
        if maintainer.take_clicks(&area).is_err() {
            return;
        }
    }
}

/// The maintainer's X socket.
struct XSocket(Rc<Maintainer>);

impl AsRawFd for XSocket {
    fn as_raw_fd(&self) -> RawFd {
        self.0.conn.stream().as_raw_fd()
    }
}

/// The x11rb side of one embedded attempt: the host window, GTK's focus
/// window in it, our container, the child tracked in it, whether we last left
/// the two mapped, and whether the pointer is on the child.
pub(super) struct Maintainer {
    pub(super) conn: RustConnection,
    pub(super) host: u32,
    pub(super) container: u32,
    pub(super) gtk_focus: u32,
    pub(super) child: Cell<u32>,
    pub(super) shown: Cell<bool>,
    pub(super) pointer_inside: Cell<bool>,
}

impl Maintainer {
    /// Track the window xfreerdp has mapped in the container, when it opens
    /// one and when it replaces it. One not mapped yet is left alone: hiding
    /// the container first, for a hidden tab, would keep xfreerdp from seeing
    /// its window become viewable, which it waits for.
    fn discover(&self) {
        let windows = child_windows(&self.conn, self.container);
        let child = self.child.get();
        if windows.contains(&child) {
            return;
        }
        if child != 0 {
            self.forget();
        }
        let newest = windows.iter().rfind(|&&w| window_mapped(&self.conn, w));
        if let Some(&window) = newest {
            self.track(window);
        }
    }

    /// Let go of a window that is gone: take the keyboard back from around it
    /// and put the container out of the way again, mapped for the next one.
    fn forget(&self) {
        self.settle_focus(false);
        configure_child(&self.conn, self.container, -1, -1, 1, 1);
        set_child_mapped(&self.conn, self.container, true);
        self.child.set(0);
        self.shown.set(true);
        self.pointer_inside.set(false);
    }

    /// Track `child`, a window xfreerdp has mapped.
    pub(super) fn track(&self, child: u32) {
        self.child.set(child);
        let inside = watch_pointer(&self.conn, self.container, child);
        self.pointer_inside.set(inside.unwrap_or_else(|err| {
            tracing::warn!(error = %err, "clicks on the RDP desktop will not focus it");
            false
        }));
    }

    /// Mirror the area onto our windows: the container on the area with the
    /// child filling it while `visible`, both unmapped while it is not.
    pub(super) fn sync(&self, area: &gtk4::DrawingArea, visible: bool) {
        let child = self.child.get();
        if child == 0 {
            return;
        }
        if visible {
            let origin = area_origin(area).unwrap_or((0, 0));
            let size = (area.width(), area.height());
            let (x, y, width, height) = device_rect(origin, size, area.scale_factor());
            configure_child(&self.conn, self.container, x, y, width, height);
            configure_child(&self.conn, child, 0, 0, width, height);
        }
        if visible != self.shown.get() {
            if !visible {
                // Before X drops the focus along with what holds it.
                self.settle_focus(false);
            }
            set_child_mapped(&self.conn, self.container, visible);
            set_child_mapped(&self.conn, child, visible);
            self.shown.set(visible);
        }
    }

    /// Give the keyboard to the desktop or back to GTK. Only while the
    /// desktop is on screen: a hidden RDP tab must never take the keys
    /// typed into another tab.
    pub(super) fn sync_focus(&self, area: &gtk4::DrawingArea) {
        if self.child.get() == 0 || !area.is_mapped() {
            return;
        }
        let remote = desktop_has_focus(area);
        if remote && !area.is_focus() {
            // Off the tab bar: while GTK's focus is there, clicking another
            // tab does not focus that tab's content.
            area.grab_focus();
        }
        self.settle_focus(remote);
    }

    fn settle_focus(&self, remote: bool) {
        let child = self.child.get();
        settle_focus(
            &self.conn,
            self.host,
            self.gtk_focus,
            self.container,
            child,
            remote,
        );
    }

    /// A click on the desktop focuses it, as a click on any widget would.
    pub(super) fn take_clicks(
        &self,
        area: &gtk4::DrawingArea,
    ) -> Result<(), x11rb::errors::ConnectionError> {
        if child_clicked(&self.conn, self.child.get(), &self.pointer_inside)? && area.is_mapped() {
            area.grab_focus();
            self.sync_focus(area);
        }
        Ok(())
    }
}

/// Whether GTK's focus leaves the keyboard to the desktop: it is on the
/// area, nowhere, or on a container around it — GTK parks it on the tab bar
/// after a tab switch, where typing would go nowhere.
pub(super) fn desktop_has_focus(area: &gtk4::DrawingArea) -> bool {
    match area.root().and_then(|root| root.focus()) {
        None => true,
        Some(focus) => focus == *area || area.is_ancestor(&focus),
    }
}
