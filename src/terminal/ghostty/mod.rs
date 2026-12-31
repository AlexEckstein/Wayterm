//! The libghostty-vt backend (doc 02 §GhosttyBackend), built
//! only with the `backend-ghostty` feature.
//!
//! - [`ffi`] declares `shim.c`, a narrow C layer over the pinned
//!   libghostty-vt C API (doc 02 §libghostty-vt pin).
//! - [`engine::Engine`] owns one terminal, and its search, safely and needs
//!   no display.
//! - [`view::GhosttyView`] is the GTK4 widget that paints the engine's
//!   grid snapshot and its Kitty images, lights search matches, and turns
//!   keys, mouse, wheel and focus events into input or local selection and
//!   scrolling.
//! - [`GhosttyBackend`] puts them behind [`TerminalBackend`].

pub mod engine;
pub mod ffi;
pub mod view;

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{Widget, pango};
use tokio::sync::mpsc;

use super::backend::{
    TerminalBackend, TerminalEvent, TerminalFeatures, clamp_opacity, mark_translucent,
};
use super::color_scheme;
use super::vte::{EventSender, MAX_WAITING_EVENTS};
use engine::{ClipboardDestination, Effect, Engine, Scroll};
use view::GhosttyView;
pub use view::install_options;

/// The linked libghostty-vt's version, such as `1.0.0`.
pub fn version() -> String {
    // SAFETY: a static NUL-terminated string the library owns.
    let version = unsafe { std::ffi::CStr::from_ptr(ffi::wt_ghostty_version()) };
    version.to_string_lossy().into_owned()
}

/// The grid a backend starts with, before its widget is allocated.
const INITIAL_GRID: (u16, u16) = (80, 24);

/// The engine and the event queue, shared by the backend and its widget.
struct Shared {
    engine: Engine,
    events: EventSender,
    watchers: Watchers,
}

/// What the tab follows the shell by (doc 07 §Following the shell), as
/// VTE's `commit`, `contents-changed` and `current-directory-uri-changed`
/// signals; connected through [`GhosttyView`].
#[derive(Default)]
struct Watchers {
    input: WatchList<InputWatch>,
    output: WatchList<dyn Fn()>,
    directory: WatchList<dyn Fn(&str)>,
    /// A BEL; [`GhosttyView`] rings.
    bell: WatchList<dyn Fn()>,
    /// A program's clipboard write; [`GhosttyView`] applies it.
    clipboard: WatchList<ClipboardWatch>,
}

type InputWatch = dyn Fn(&[u8]);
type ClipboardWatch = dyn Fn(ClipboardDestination, &str);
type WatchList<F> = RefCell<Vec<Rc<F>>>;

/// A copy of the list, so a watcher may connect another while it runs.
fn each<F: ?Sized>(list: &WatchList<F>) -> Vec<Rc<F>> {
    list.borrow().clone()
}

impl Shared {
    /// Forward an engine effect as a terminal event; a reported directory
    /// and a clipboard write go to the watchers instead. The remote's
    /// output raises these, so past [`MAX_WAITING_EVENTS`] they are
    /// dropped.
    fn emit(&self, effects: Vec<Effect>) {
        // One ring for all the BELs of one chunk of output.
        let mut rung = false;
        for effect in effects {
            let event = match effect {
                Effect::Pty(reply) => TerminalEvent::DataOut(reply),
                Effect::Bell => {
                    if !std::mem::replace(&mut rung, true) {
                        for ring in each(&self.watchers.bell) {
                            ring();
                        }
                    }
                    TerminalEvent::Bell
                }
                Effect::Notification { title, body } => TerminalEvent::Notification { title, body },
                Effect::Pwd(dir) => {
                    for watch in each(&self.watchers.directory) {
                        watch(&dir);
                    }
                    continue;
                }
                Effect::ClipboardWrite { destination, text } => {
                    for watch in each(&self.watchers.clipboard) {
                        watch(destination, &text);
                    }
                    continue;
                }
            };
            self.events.send_capped(event, MAX_WAITING_EVENTS);
        }
    }

    /// Output from the remote side.
    fn output(&self, data: &[u8]) {
        let effects = self.engine.write(data);
        self.emit(effects);
        for watch in each(&self.watchers.output) {
            watch();
        }
    }

    /// Input for the remote side; the view follows it to the bottom.
    fn input(&self, data: Vec<u8>) {
        if !data.is_empty() {
            self.engine.scroll(Scroll::Bottom);
            self.report(data);
        }
    }

    /// Bytes for the remote side that nobody typed, such as mouse and
    /// focus reports: the viewport stays where it is.
    fn report(&self, data: Vec<u8>) {
        if !data.is_empty() {
            for watch in each(&self.watchers.input) {
                watch(&data);
            }
            self.events.send(TerminalEvent::DataOut(data));
        }
    }
}

/// A libghostty-vt terminal drawn by [`GhosttyView`]. Main thread only.
pub struct GhosttyBackend {
    shared: Rc<Shared>,
    view: GhosttyView,
}

impl GhosttyBackend {
    /// Build the engine and its widget; events go to `event_tx`, the
    /// bounded channel the transport pump consumes. `None` if
    /// libghostty-vt cannot allocate a terminal.
    pub fn new(event_tx: mpsc::Sender<TerminalEvent>) -> Option<Self> {
        let engine = Engine::new(INITIAL_GRID.0, INITIAL_GRID.1)?;
        let shared = Rc::new(Shared {
            engine,
            events: EventSender::new(event_tx),
            watchers: Watchers::default(),
        });
        let view = GhosttyView::new(shared.clone());
        Some(Self { shared, view })
    }

    fn engine(&self) -> &Engine {
        &self.shared.engine
    }
}

impl TerminalBackend for GhosttyBackend {
    fn widget(&self) -> Widget {
        self.view.clone().upcast()
    }

    fn write(&self, data: &[u8]) {
        self.shared.output(data);
        self.view.queue_draw();
    }

    /// Typed-input path: straight onto the `DataOut` queue, like keys.
    fn send_input(&self, data: &[u8]) {
        self.shared.input(data.to_vec());
        self.view.queue_draw();
    }

    /// Resize the grid now; the widget's next allocation still wins.
    fn set_size(&self, rows: u32, cols: u32) {
        let clamp = |n: u32| u16::try_from(n).unwrap_or(u16::MAX).max(1);
        self.view.request_grid(clamp(rows), clamp(cols));
    }

    fn features(&self) -> TerminalFeatures {
        TerminalFeatures {
            search: true,
            color_schemes: true,
            scrollback_search: true,
            url_detection: true,
            sixel_graphics: false,
            kitty_graphics: true,
            custom_fonts: true,
            reflow: true,
            alternate_screen: true,
            scrollback_config: true,
        }
    }

    /// A built-in palette by name ([`color_scheme::by_name`]), as in VTE;
    /// an unknown name leaves the colors as they are. Until the first call
    /// the engine has libghostty-vt's built-in colors.
    fn set_color_scheme(&self, name: &str) {
        let Some(scheme) = color_scheme::by_name(name) else {
            return;
        };
        let scheme = scheme.with_colors(self.view.default_colors());
        if !self.engine().set_color_scheme(&scheme) {
            tracing::warn!(scheme = %name, "the terminal refused the color scheme");
        }
        self.view.queue_draw();
    }

    fn set_font(&self, font_desc: &pango::FontDescription) {
        self.view.set_font(font_desc);
    }

    fn set_opacity(&self, opacity: f64) {
        let opacity = clamp_opacity(opacity);
        self.view.set_opacity(opacity as f32);
        mark_translucent(&self.view, opacity);
    }

    fn set_scrollback_limit(&self, lines: u32) {
        self.engine()
            .set_scrollback_lines(usize::try_from(lines).unwrap_or(usize::MAX));
    }

    fn selected_text(&self) -> Option<String> {
        self.engine().selection_text()
    }

    /// Blank cells are no text: the clipboard keeps what it holds, as
    /// PRIMARY does.
    fn copy_selection(&self) {
        if let Some(text) = self.selected_text().filter(|text| !text.is_empty()) {
            self.view.clipboard().set_text(&text);
        }
    }

    /// Bracketed when the program enabled mode 2004.
    fn paste(&self, text: &str) {
        self.shared.input(self.engine().encode_paste(text));
        self.view.queue_draw();
    }

    fn select_all(&self) {
        self.engine().select_all();
        self.view.copy_primary();
        self.view.queue_draw();
    }

    /// A full reset, as VTE's `clear` does.
    fn clear(&self) {
        self.reset();
    }

    /// Case-sensitive, through the scrollback, wrapping around; the match
    /// is highlighted and scrolled into view, the selection left alone. An
    /// empty query clears the highlight.
    fn search(&self, text: &str, reverse: bool) {
        self.engine().search(text, reverse);
        self.view.queue_draw();
    }

    fn scrollback_text(&self) -> Option<String> {
        self.engine().screen_text()
    }

    fn scroll_to_top(&self) {
        self.engine().scroll(Scroll::Top);
        self.view.queue_draw();
    }

    fn scroll_to_bottom(&self) {
        self.engine().scroll(Scroll::Bottom);
        self.view.queue_draw();
    }

    fn reset(&self) {
        self.engine().reset();
        self.view.queue_draw();
    }

    fn name(&self) -> &str {
        "ghostty"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn description(&self) -> &str {
        "libghostty-vt engine with a GTK4 render widget"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::dialogs::auth::tests::acquire_default_ctx;
    use gtk4::glib;

    fn shared_with(tx: mpsc::Sender<TerminalEvent>) -> Shared {
        Shared {
            engine: Engine::new(INITIAL_GRID.0, INITIAL_GRID.1).expect("engine"),
            events: EventSender::new(tx),
            watchers: Watchers::default(),
        }
    }

    fn shared() -> (Shared, mpsc::Receiver<TerminalEvent>) {
        let (tx, rx) = mpsc::channel(8);
        (shared_with(tx), rx)
    }

    /// Everything sent and parked, taken one event at a time: each lets the
    /// drain on the main context fill the channel again.
    fn drained(rx: &mut mpsc::Receiver<TerminalEvent>) -> impl Iterator<Item = TerminalEvent> {
        let ctx = glib::MainContext::default();
        std::iter::from_fn(move || {
            for _ in 0..1000 {
                if !ctx.iteration(false) {
                    break;
                }
            }
            rx.try_recv().ok()
        })
    }

    /// OSC 9 and OSC 777 leave the backend as `Notification`, on the same
    /// queue as every other event and in order with them.
    #[test]
    fn notifications_leave_as_terminal_events() {
        let (shared, mut rx) = shared();
        shared.output(b"\x1b]9;done\x1b\\\x07\x1b]777;notify;CI;green\x1b\\");
        let notification = |title: &str, body: &str| TerminalEvent::Notification {
            title: title.into(),
            body: body.into(),
        };
        assert_eq!(rx.try_recv(), Ok(notification("", "done")));
        assert_eq!(rx.try_recv(), Ok(TerminalEvent::Bell));
        assert_eq!(rx.try_recv(), Ok(notification("CI", "green")));
        assert!(rx.try_recv().is_err());
    }

    /// What program output raises waits for the transport only up to a
    /// cap, so a remote that asks and does not read costs no more memory.
    /// What the user types is never dropped.
    #[test]
    fn a_flood_of_queries_does_not_pile_up_replies() {
        let _owned = acquire_default_ctx();
        let (tx, mut rx) = mpsc::channel(1);
        let shared = shared_with(tx);
        shared.output(&b"\x1b[c".repeat(100_000));
        shared.output(&b"\x07\x1b]9;n\x1b\\".repeat(1_000));
        shared.input(b"x".to_vec());

        let events: Vec<TerminalEvent> = drained(&mut rx).collect();
        // One in the channel, the cap behind it, and the key.
        assert_eq!(events.len(), MAX_WAITING_EVENTS + 2);
        assert_eq!(events.last(), Some(&TerminalEvent::DataOut(b"x".to_vec())));
    }

    /// The cap counts events, and one can be large: a query that names as
    /// many colors as the parser takes is answered with 12 KB.
    #[test]
    fn the_largest_replies_waiting_stay_within_megabytes() {
        let _owned = acquire_default_ctx();
        let (tx, mut rx) = mpsc::channel(1);
        let shared = shared_with(tx);
        let query = format!("\x1b]4{}\x07", ";1;?".repeat(510));
        for _ in 0..6_000 {
            shared.output(query.as_bytes());
        }

        let waited: usize = drained(&mut rx)
            .map(|event| match event {
                TerminalEvent::DataOut(reply) => reply.len(),
                other => panic!("{other:?}"),
            })
            .sum();
        assert!(waited > 4 << 20, "the queries were answered: {waited}");
        assert!(waited < 64 << 20, "{waited} bytes of replies waited");
    }
}
