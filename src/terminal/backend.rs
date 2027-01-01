use std::sync::Arc;

use gtk4::prelude::*;
use gtk4::{Widget, gdk, pango};
use tokio::sync::mpsc;

use crate::backpressure::IdleSender;

/// Capabilities a backend supports — the UI hides what is unsupported.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TerminalFeatures {
    pub search: bool,
    pub color_schemes: bool,
    pub scrollback_search: bool,
    pub url_detection: bool,
    pub sixel_graphics: bool,
    pub kitty_graphics: bool,
    pub custom_fonts: bool,
    pub reflow: bool,
    pub alternate_screen: bool,
    pub scrollback_config: bool,
}

/// Events flowing out of the terminal toward the transport pump.
#[derive(Clone, Debug, PartialEq)]
pub enum TerminalEvent {
    DataOut(Vec<u8>),
    SizeChange {
        rows: u32,
        cols: u32,
    },
    Bell,
    /// A program asked for a desktop notification (OSC 9, OSC 777). `title`
    /// is empty when the protocol has none. Remote text, shown only through
    /// [`tray::terminal_alert`](crate::ui::tray::terminal_alert).
    Notification {
        title: String,
        body: String,
    },
    Closed,
}

/// How every GTK backend sends its events: never blocking the main
/// thread (doc 02 §Backpressure).
pub(super) type EventSender = IdleSender<TerminalEvent>;

/// A terminal backend (doc 02): VTE, Ghostty when compiled in, or
/// [`FakeBackend`](super::FakeBackend) in tests.
///
/// Bytes come in through [`write`](Self::write); events go out through the
/// channel the backend was built with. There is deliberately no `Send`
/// bound: widget backends hold GTK objects and live on the main thread.
pub trait TerminalBackend {
    /// The widget to embed in a tab.
    fn widget(&self) -> Widget;
    /// Transport bytes → terminal. Main thread only.
    fn write(&self, data: &[u8]);
    /// Input → transport, as if typed (macro playback, doc 12): sent as
    /// `DataOut` through the same queue as keystrokes. Main thread only.
    fn send_input(&self, data: &[u8]);
    fn set_size(&self, rows: u32, cols: u32);
    fn features(&self) -> TerminalFeatures;

    // Appearance — no-ops where unsupported.
    fn set_color_scheme(&self, name: &str);
    fn set_font(&self, font_desc: &pango::FontDescription);
    fn set_opacity(&self, opacity: f64);
    fn set_scrollback_limit(&self, lines: u32);

    // Interaction.
    fn selected_text(&self) -> Option<String>;
    fn copy_selection(&self);
    fn paste(&self, text: &str);
    fn select_all(&self);
    fn clear(&self);

    // Scrollback.
    fn search(&self, text: &str, reverse: bool);
    fn scrollback_text(&self) -> Option<String>;
    fn scroll_to_top(&self);
    fn scroll_to_bottom(&self);

    fn reset(&self);

    // Identity.
    fn name(&self) -> &str;
    fn version(&self) -> &str;
    fn description(&self) -> &str;
}

/// The CSS class a backend's widget carries while its default background
/// is translucent; the window clears its own background under it (doc 02
/// §Opacity).
pub const TRANSLUCENT_CLASS: &str = "wayterm-translucent";

/// `opacity` as a backend applies it: clamped to `0..=1`, NaN opaque.
pub(super) fn clamp_opacity(opacity: f64) -> f64 {
    if opacity.is_nan() {
        1.0
    } else {
        opacity.clamp(0.0, 1.0)
    }
}

/// Add or drop [`TRANSLUCENT_CLASS`] on `widget` for a clamped `opacity`.
pub(super) fn mark_translucent(widget: &impl IsA<Widget>, opacity: f64) {
    if opacity < 1.0 {
        widget.add_css_class(TRANSLUCENT_CLASS);
    } else {
        widget.remove_css_class(TRANSLUCENT_CLASS);
    }
}

/// An sRGB color as GTK takes it, at `alpha`.
pub fn rgba([r, g, b]: [u8; 3], alpha: f32) -> gdk::RGBA {
    gdk::RGBA::new(
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
        alpha,
    )
}

/// A backend plus the receiver for the events it emits; the receiver goes
/// to the transport pump ([`TerminalTab`](crate::ui::tabs::terminal_tab::TerminalTab)).
pub struct TerminalHandle {
    pub backend: Arc<dyn TerminalBackend>,
    pub events: mpsc::Receiver<TerminalEvent>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opacity_clamps_to_the_unit_range_and_nan_is_opaque() {
        assert_eq!(clamp_opacity(0.8), 0.8);
        assert_eq!(clamp_opacity(-1.0), 0.0);
        assert_eq!(clamp_opacity(2.0), 1.0);
        assert_eq!(clamp_opacity(f64::NAN), 1.0);
    }
}
