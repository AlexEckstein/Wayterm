//! X11 embedding helpers for the RDP tab: find the area's XID, track the
//! xfreerdp child window, and keep it sized, mapped and focused. GTK
//! thread only; the x11rb connection never leaves it.

use std::cell::Cell;

use gtk4::prelude::*;
use x11rb::rust_connection::RustConnection;

/// What the area's surface says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum XidState {
    /// Not mapped yet (or a zero XID): keep polling.
    Unmapped,
    /// Mapped but not X11 (Wayland-native GDK): show the choice view.
    Wayland,
    /// The host window id to spawn xfreerdp into.
    Ready(u32),
}

/// Read the host XID off a (possibly unmapped) area.
pub(super) fn surface_xid(area: &gtk4::DrawingArea) -> XidState {
    let Some(native) = area.native() else {
        return XidState::Unmapped;
    };
    let Some(surface) = native.surface() else {
        return XidState::Unmapped;
    };
    match surface.downcast::<gdk4_x11::X11Surface>() {
        Ok(x11) => match u32::try_from(x11.xid()) {
            Ok(xid) if xid != 0 => XidState::Ready(xid),
            _ => XidState::Unmapped,
        },
        Err(_) => XidState::Wayland,
    }
}

/// All current children of the host window; empty when the query fails.
pub(super) fn child_windows(conn: &RustConnection, host: u32) -> Vec<u32> {
    use x11rb::protocol::xproto::ConnectionExt;
    conn.query_tree(host)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|tree| tree.children)
        .unwrap_or_default()
}

/// Our freshly spawned child: the youngest window under `host` that was not
/// in `baseline` (the tree snapshot taken before OUR spawn). A pre-existing
/// child — GTK itself keeps at least one under the toplevel, and an orphan
/// from a killed previous run may linger — is never ours. `None` when
/// nothing new appeared yet.
pub(super) fn track_newcomer(baseline: &[u32], children: &[u32]) -> Option<u32> {
    children
        .iter()
        .rev()
        .find(|child| !baseline.contains(child))
        .copied()
}

/// Resize our tracked child to the area allocation at the area's
/// surface-relative origin; a zero child or size is a no-op. Errors are
/// ignored: the 250 ms poll retries.
pub(super) fn configure_child(
    conn: &RustConnection,
    child: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt};
    if child == 0 || width <= 0 || height <= 0 {
        return;
    }
    let aux = ConfigureWindowAux::new()
        .x(x)
        .y(y)
        .width(width as u32)
        .height(height as u32);
    let _ = conn
        .configure_window(child, &aux)
        .map(|cookie| cookie.check());
    let _ = conn.flush();
}

/// Map or unmap our tracked child. GTK knows nothing of the foreign
/// window, so when the area is hidden (another tab selected, the window
/// sent to the tray, the tab closed) the remote desktop would otherwise
/// stay drawn over whatever the toplevel shows next.
pub(super) fn set_child_mapped(conn: &RustConnection, child: u32, mapped: bool) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt;
    let _ = if mapped {
        conn.map_window(child)
    } else {
        conn.unmap_window(child)
    };
    let _ = conn.flush();
}

/// The area's origin in toplevel-surface coordinates. The host XID comes
/// from `native().surface()` — the toplevel window, which the area shares —
/// so the child must sit at the translated origin, not at (0, 0).
pub(super) fn area_origin(area: &gtk4::DrawingArea) -> Option<(i32, i32)> {
    let root = area.root()?;
    let point = area.compute_point(&root, &gtk4::graphene::Point::new(0.0, 0.0))?;
    Some((point.x() as i32, point.y() as i32))
}

/// The 1x1 child GTK keeps X focus on. A window manager's `WM_TAKE_FOCUS`
/// makes GTK move focus there, so focus hardly ever sits on the toplevel
/// itself. GTK names it in `_NET_WM_USER_TIME_WINDOW`; the toplevel stands
/// in if it does not.
pub(super) fn gtk_focus_window(conn: &RustConnection, host: u32) -> u32 {
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};
    let named = || {
        let atom = conn
            .intern_atom(false, b"_NET_WM_USER_TIME_WINDOW")
            .ok()?
            .reply()
            .ok()?
            .atom;
        conn.get_property(false, host, atom, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
    };
    named().filter(|window| *window != 0).unwrap_or(host)
}

/// Move X input focus to whichever side should have the keyboard: our
/// child when `remote`, GTK otherwise. Focus held by any other window (a
/// dialog, another application) is never touched.
pub(super) fn settle_focus(
    conn: &RustConnection,
    host: u32,
    gtk_focus: u32,
    child: u32,
    remote: bool,
) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, InputFocus};
    let Some(focus) = conn
        .get_input_focus()
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.focus)
    else {
        return;
    };
    let target = if remote && (focus == host || focus == gtk_focus) {
        child
    } else if !remote && focus == child {
        gtk_focus
    } else {
        return;
    };
    let _ = conn.set_input_focus(InputFocus::PARENT, target, x11rb::CURRENT_TIME);
    let _ = conn.flush();
}

/// Ask for every button press on the display. Clicks on the child go to
/// xfreerdp alone: GTK never sees them, and X lets only one client select
/// them. Raw events have no such limit.
pub(super) fn watch_clicks(
    conn: &RustConnection,
    host: u32,
) -> Result<(), x11rb::errors::ReplyError> {
    use x11rb::protocol::xinput::{ConnectionExt as _, Device, EventMask, XIEventMask};
    use x11rb::protocol::xproto::ConnectionExt as _;
    // Before 2.1, raw events stop while another client grabs the pointer,
    // which xfreerdp does on a click.
    conn.xinput_xi_query_version(2, 2)?.reply()?;
    let root = conn.query_tree(host)?.reply()?.root;
    let mask = EventMask {
        deviceid: Device::ALL_MASTER.into(),
        mask: vec![XIEventMask::RAW_BUTTON_PRESS],
    };
    conn.xinput_xi_select_events(root, &[mask])?.check()
}

/// Ask for the pointer entering and leaving our child; returns whether it
/// is there now.
pub(super) fn watch_pointer(
    conn: &RustConnection,
    host: u32,
    child: u32,
) -> Result<bool, x11rb::errors::ReplyError> {
    use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt, EventMask};
    let crossings = EventMask::ENTER_WINDOW | EventMask::LEAVE_WINDOW;
    let aux = ChangeWindowAttributesAux::new().event_mask(crossings);
    conn.change_window_attributes(child, &aux)?.check()?;
    Ok(conn.query_pointer(host)?.reply()?.child == child)
}

/// Drain the queued events; true when the last click (not the wheel,
/// buttons 4 and up) landed on our child. Raw events carry no position, and
/// the pointer may have moved on since, so `inside` follows the crossings
/// queued in order with them.
pub(super) fn child_clicked(
    conn: &RustConnection,
    child: u32,
    inside: &Cell<bool>,
) -> Result<bool, x11rb::errors::ConnectionError> {
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::NotifyDetail;
    let mut clicked = false;
    while let Some(event) = conn.poll_for_event()? {
        match event {
            Event::EnterNotify(enter) if enter.event == child => inside.set(true),
            // INFERIOR: into a window of the child's own.
            Event::LeaveNotify(leave)
                if leave.event == child && leave.detail != NotifyDetail::INFERIOR =>
            {
                inside.set(false);
            }
            Event::XinputRawButtonPress(press) if press.detail <= 3 => clicked = inside.get(),
            _ => {}
        }
    }
    Ok(clicked)
}

/// The embed container: one X11-backed child area. No controllers — the
/// remote desktop consumes input, and Tier-2 shortcuts must not intercept
/// keys (doc 08 §Tabs).
pub(super) fn build_area() -> gtk4::DrawingArea {
    let area = gtk4::DrawingArea::new();
    area.set_hexpand(true);
    area.set_vexpand(true);
    area.set_focusable(true);
    area.set_focus_on_click(true);
    area
}
