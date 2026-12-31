//! What a tab needs from a terminal's widget that
//! [`TerminalBackend`](super::TerminalBackend) does not carry: the shell's
//! reports, its input and output, and the measured grid. Each function asks
//! which backend's widget it was given; a widget of neither gets no hooks
//! and has no grid.

use vte4::prelude::*;

#[cfg(feature = "backend-ghostty")]
use super::ghostty::view::GhosttyView;
use super::vte::grid_from_counts;

/// Call `report` with each directory the shell reports, as the raw URI:
/// VTE's `current-directory-uri-changed`, or the Ghostty view's hook.
pub fn connect_directory(terminal: &gtk4::Widget, report: impl Fn(&str) + 'static) {
    #[cfg(feature = "backend-ghostty")]
    if let Some(view) = terminal.downcast_ref::<GhosttyView>() {
        view.connect_directory(report);
        return;
    }
    if let Some(vte) = terminal.downcast_ref::<vte4::Terminal>() {
        vte.connect_current_directory_uri_changed(move |term| {
            if let Some(uri) = term.current_directory_uri() {
                report(&uri);
            }
        });
    }
}

/// Call `watch` with input on its way to the remote side: VTE's `commit`, or
/// the Ghostty view's hook.
pub fn connect_input(terminal: &gtk4::Widget, watch: impl Fn(&[u8]) + 'static) {
    #[cfg(feature = "backend-ghostty")]
    if let Some(view) = terminal.downcast_ref::<GhosttyView>() {
        view.connect_input(watch);
        return;
    }
    if let Some(vte) = terminal.downcast_ref::<vte4::Terminal>() {
        vte.connect_commit(move |_, text, _| watch(text.as_bytes()));
    }
}

/// Call `watch` after output: VTE's `contents-changed`, or the Ghostty
/// view's hook.
pub fn connect_output(terminal: &gtk4::Widget, watch: impl Fn() + 'static) {
    #[cfg(feature = "backend-ghostty")]
    if let Some(view) = terminal.downcast_ref::<GhosttyView>() {
        view.connect_output(watch);
        return;
    }
    if let Some(vte) = terminal.downcast_ref::<vte4::Terminal>() {
        vte.connect_contents_changed(move |_| watch());
    }
}

/// `terminal`'s grid as `(rows, cols)`: once it is allocated, what fits it.
pub fn measured_grid(terminal: &gtk4::Widget) -> Option<(u32, u32)> {
    #[cfg(feature = "backend-ghostty")]
    if let Some(view) = terminal.downcast_ref::<GhosttyView>() {
        return Some(view.grid());
    }
    terminal
        .downcast_ref::<vte4::Terminal>()
        .map(|vte| grid_from_counts(vte.row_count(), vte.column_count()))
}
