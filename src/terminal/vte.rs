mod options;

use std::cell::Cell;

use gtk4::{Widget, gdk, pango};
use tokio::sync::mpsc;
use vte4::Terminal as VteTerminal;
use vte4::prelude::*;

use super::backend::{
    TRANSLUCENT_CLASS, TerminalBackend, TerminalEvent, TerminalFeatures, clamp_opacity,
    mark_translucent,
};
use super::color_scheme::{self, Rgb};
use crate::backpressure::IdleSender;
pub use options::install_options;

/// VTE requires this on search regexes; vte4 does not export it.
const PCRE2_MULTILINE: u32 = 0x0000_0400;

/// The loaded VTE library's version, such as `0.84.0`.
pub fn vte_version() -> String {
    // SAFETY: plain getters for the loaded library's version.
    let (major, minor, micro) = unsafe {
        (
            vte4::ffi::vte_get_major_version(),
            vte4::ffi::vte_get_minor_version(),
            vte4::ffi::vte_get_micro_version(),
        )
    };
    format!("{major}.{minor}.{micro}")
}

/// The built-in backend: the GTK4 VTE widget (doc 02). Main thread only.
pub struct VteBackend {
    terminal: VteTerminal,
    /// The queue `commit` feeds, for input `feed_child` cannot carry.
    input: EventSender,
    /// The default background in force, painted at `opacity`; `None` keeps
    /// VTE's own until a scheme is set.
    background: Cell<Option<Rgb>>,
    opacity: Cell<f64>,
}

impl VteBackend {
    /// Build the widget and wire its signals to `event_tx`, the bounded
    /// channel the transport pump consumes.
    pub fn new(event_tx: mpsc::Sender<TerminalEvent>) -> Self {
        let terminal = VteTerminal::new();
        let sender = EventSender::new(event_tx);

        let input = sender.clone();
        let commit = sender.clone();
        terminal.connect_commit(move |_, data, size| {
            // The binding reads the text as a C string, which stops at the
            // NUL a key such as Ctrl+Space types. `size` counts it.
            let mut bytes = data.as_bytes().to_vec();
            bytes.resize(size as usize, 0);
            // Replies to the remote's queries come this way too.
            commit.send_capped(TerminalEvent::DataOut(bytes), MAX_WAITING_EVENTS);
        });

        // Widget allocation changes (pane drags, window resizes) only show up
        // as new row/column counts on `contents-changed`, which also fires on
        // every byte of output — so only a changed grid is sent. A program's
        // `resize-window` request is not connected: nothing resizes for it.
        let last = Cell::new(grid_from_counts(
            terminal.row_count(),
            terminal.column_count(),
        ));
        terminal.connect_contents_changed(move |term| {
            let grid = grid_from_counts(term.row_count(), term.column_count());
            if last.replace(grid) != grid {
                sender.send(TerminalEvent::SizeChange {
                    rows: grid.0,
                    cols: grid.1,
                });
            }
        });

        // Off by default. A library built without SIXEL stays off.
        terminal.set_enable_sixel(true);
        clear_css_background_when_translucent();
        options::follow_options(&terminal);
        Self {
            terminal,
            input,
            background: Cell::new(None),
            opacity: Cell::new(1.0),
        }
    }

    /// The default background at the current opacity. VTE fades only this
    /// color: cells a program colors stay opaque.
    fn apply_background(&self) {
        let mut background = match self.background.get() {
            Some(rgb) => rgba(rgb),
            None => self.terminal.color_background_for_draw(),
        };
        background.set_alpha(self.opacity.get() as f32);
        self.terminal.set_color_background(&background);
    }
}

/// VTE's own stylesheet paints the widget's CSS background under the
/// cells; a translucent terminal drops it. Added once per process, above
/// VTE's priority.
fn clear_css_background_when_translucent() {
    thread_local! {
        static INSTALLED: Cell<bool> = const { Cell::new(false) };
    }
    if INSTALLED.get() {
        return;
    }
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = gtk4::CssProvider::new();
    provider.load_from_string(&format!(
        "vte-terminal.{TRANSLUCENT_CLASS} {{ background: none; }}"
    ));
    gtk4::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    INSTALLED.set(true);
}

/// How every GTK backend sends its events: never blocking the main
/// thread (doc 02 §Backpressure).
pub(super) type EventSender = IdleSender<TerminalEvent>;

/// How many events may wait for the pump before more of what remote output
/// raises is dropped ([`IdleSender::send_capped`]). A reply can be 13 KB (a
/// query that names many colors), so this is tens of megabytes at worst.
pub(super) const MAX_WAITING_EVENTS: usize = 4_096;

/// VTE reports signed cell counts; never emit a zero or negative grid.
fn grid_from_counts(rows: i64, cols: i64) -> (u32, u32) {
    (
        rows.clamp(1, u32::MAX.into()) as u32,
        cols.clamp(1, u32::MAX.into()) as u32,
    )
}

fn rgba(Rgb(r, g, b): Rgb) -> gdk::RGBA {
    let channel = |c: u8| f32::from(c) / 255.0;
    gdk::RGBA::new(channel(r), channel(g), channel(b), 1.0)
}

impl TerminalBackend for VteBackend {
    fn widget(&self) -> Widget {
        self.terminal.clone().upcast()
    }

    fn write(&self, data: &[u8]) {
        self.terminal.feed(data);
    }

    /// `feed_child` emits `commit`, so input takes the keystroke path,
    /// `commit` listeners included. The `commit` binding reads its text
    /// as a NUL-terminated UTF-8 string, so anything else (`<0xFF>`,
    /// `<Ctrl-@>`) joins the same queue directly instead — still in order.
    /// A typed NUL has only that signal, whose byte count restores it.
    fn send_input(&self, data: &[u8]) {
        if std::str::from_utf8(data).is_ok() && !data.contains(&0) {
            self.terminal.feed_child(data);
        } else {
            self.input.send(TerminalEvent::DataOut(data.to_vec()));
        }
    }

    fn set_size(&self, rows: u32, cols: u32) {
        self.terminal.set_size(cols.into(), rows.into());
    }

    fn features(&self) -> TerminalFeatures {
        TerminalFeatures {
            search: true,
            color_schemes: true,
            scrollback_search: true,
            url_detection: true,
            // What the widget says: only the library knows its build.
            sixel_graphics: self.terminal.enables_sixel(),
            kitty_graphics: false,
            custom_fonts: true,
            reflow: true,
            alternate_screen: true,
            scrollback_config: true,
        }
    }

    /// A built-in palette by name ([`color_scheme::by_name`]); an unknown
    /// name leaves the colors as they are.
    fn set_color_scheme(&self, name: &str) {
        let Some(scheme) = color_scheme::by_name(name) else {
            return;
        };
        let scheme = scheme.with_colors(options::default_colors());
        let palette = scheme.palette.map(rgba);
        let palette: Vec<&gdk::RGBA> = palette.iter().collect();
        self.terminal.set_colors(
            Some(&rgba(scheme.foreground)),
            Some(&rgba(scheme.background)),
            &palette,
        );
        self.terminal.set_color_cursor(Some(&rgba(scheme.cursor)));
        self.terminal
            .set_color_cursor_foreground(Some(&rgba(scheme.cursor_foreground)));
        // Bold follows the palette (VTE's default), as the selection does
        // unless its options set one.
        self.terminal.set_color_bold(None);
        options::restore_selection(&self.terminal);
        self.background.set(Some(scheme.background));
        self.apply_background();
    }

    fn set_font(&self, font_desc: &pango::FontDescription) {
        self.terminal.set_font(Some(font_desc));
    }

    fn set_opacity(&self, opacity: f64) {
        let opacity = clamp_opacity(opacity);
        self.opacity.set(opacity);
        self.apply_background();
        mark_translucent(&self.terminal, opacity);
    }

    fn set_scrollback_limit(&self, lines: u32) {
        self.terminal.set_scrollback_lines(lines.into());
    }

    fn selected_text(&self) -> Option<String> {
        self.terminal
            .has_selection()
            .then(|| self.terminal.text_selected(vte4::Format::Text))
            .flatten()
            .map(|text| text.to_string())
    }

    fn copy_selection(&self) {
        if self.terminal.has_selection() {
            self.terminal.copy_clipboard_format(vte4::Format::Text);
        }
    }

    fn paste(&self, text: &str) {
        self.terminal.paste_text(text);
    }

    fn select_all(&self) {
        self.terminal.select_all();
    }

    fn clear(&self) {
        self.terminal.reset(true, true);
    }

    /// Regex search (PCRE2, case-sensitive) with wrap-around. An empty or
    /// invalid query clears the highlight instead of stepping a stale match.
    fn search(&self, text: &str, reverse: bool) {
        let regex = (!text.is_empty())
            .then(|| vte4::Regex::for_search(text, PCRE2_MULTILINE).ok())
            .flatten();
        let Some(regex) = regex else {
            self.terminal.search_set_regex(None::<&vte4::Regex>, 0);
            self.terminal.unselect_all();
            return;
        };
        self.terminal.search_set_wrap_around(true);
        self.terminal.search_set_regex(Some(&regex), 0);
        let find = || {
            if reverse {
                self.terminal.search_find_previous()
            } else {
                self.terminal.search_find_next()
            }
        };
        // With the only match selected VTE finds nothing and deselects it;
        // the second try starts afresh and selects it again.
        if !find() {
            find();
        }
    }

    /// The whole buffer, scrollback included (VTE >= 0.72). Row 0 is the
    /// oldest line and `row_count` only counts screen rows, so the range
    /// spans the scrollback limit plus the screen; VTE clamps past the end.
    /// Verified under xvfb by `tests/terminal_polish.rs`.
    fn scrollback_text(&self) -> Option<String> {
        let rows = self.terminal.row_count();
        let cols = self.terminal.column_count();
        if rows <= 0 || cols <= 0 {
            return None;
        }
        // Negative = unlimited; VTE only holds what was written anyway.
        let ring = match self.terminal.scrollback_lines() {
            n if n >= 0 => n,
            _ => 100_000,
        };
        let (text, _) =
            self.terminal
                .text_range_format(vte4::Format::Text, 0, 0, ring + rows - 1, cols - 1);
        text.map(|text| text.to_string())
    }

    fn scroll_to_top(&self) {
        if let Some(adj) = self.terminal.vadjustment() {
            adj.set_value(adj.lower());
        }
    }

    fn scroll_to_bottom(&self) {
        if let Some(adj) = self.terminal.vadjustment() {
            adj.set_value((adj.upper() - adj.page_size()).max(adj.lower()));
        }
    }

    fn reset(&self) {
        self.terminal.reset(true, true);
    }

    fn name(&self) -> &str {
        "vte"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn description(&self) -> &str {
        "VTE terminal widget (GTK4)"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_from_counts_clamps_degenerate_values() {
        assert_eq!(grid_from_counts(24, 80), (24, 80));
        assert_eq!(grid_from_counts(0, 0), (1, 1));
        assert_eq!(grid_from_counts(-5, -5), (1, 1));
        assert_eq!(grid_from_counts(i64::MAX, 80), (u32::MAX, 80));
    }
}

/// Widget checks; run from `ui::gtk_tests`.
#[cfg(test)]
pub mod gtk_tests {
    use super::*;

    /// VTE's replies to a remote that asks and reads no answer stop
    /// piling up too.
    pub fn a_flood_of_queries_does_not_pile_up_replies() {
        let (tx, mut rx) = mpsc::channel(1);
        let backend = VteBackend::new(tx);
        backend.write(&b"\x1b[c".repeat(100_000));
        backend.write(b"done");
        let context = gtk4::glib::MainContext::default();
        let start = std::time::Instant::now();
        while !backend
            .scrollback_text()
            .is_some_and(|t| t.contains("done"))
        {
            assert!(start.elapsed().as_secs() < 60, "VTE never caught up");
            context.iteration(true);
        }

        // Each event taken lets the drain fill the channel again.
        let replies = std::iter::from_fn(|| {
            for _ in 0..1000 {
                if !context.iteration(false) {
                    break;
                }
            }
            rx.try_recv().ok()
        })
        .filter(|event| matches!(event, TerminalEvent::DataOut(_)))
        .count();
        // One in the channel, and the cap behind it.
        assert_eq!(replies, MAX_WAITING_EVENTS + 1);
    }
}
