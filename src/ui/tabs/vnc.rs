//! The VNC tab page (doc 08 §VNC, §Tabs): a `DrawingArea` that blits the
//! engine's framebuffer and forwards input to it.
//!
//! The connect flow mirrors the SSH dial in `tab.rs`: the password prompt
//! blocks, so the whole dial (prompt, handshake, engine spawn) runs on the
//! blocking pool. The engine's event receiver is a tokio channel that works
//! from any executor, so a GTK-side future drains it directly — no bridge
//! task. Input goes the other way through the sync, non-blocking
//! [`VncInput`](crate::vnc::VncInput).
//!
//! ## GTK-side findings
//!
//! - **Pixels:** the framebuffer is `a << 24 | r << 16 | g << 8 | b` per
//!   `u32`, which is cairo's native-endian `RGB24` word on any host, so the
//!   blit is a per-row `to_ne_bytes` copy ([`blit_rows`]). `RGB24` (not
//!   `ARGB32`) ignores the pad byte outright.
//! - **Scaled blits need `Extend::Pad`** and a fill of just the picture
//!   rectangle, or the border pixels fade to black (`View::paint`).
//! - **Cairo strides** may exceed `width * 4`; always copy row by row.
//! - **`ImageSurface::data` needs the only reference** to the surface, so the
//!   cached surface is touched before it is handed to the context, never
//!   while a source pattern still holds it.
//! - **GDK keyvals are X11 keysyms** (doc 08): forwarded unchanged, and
//!   modifiers are plain key events of their own, so there is no modifier
//!   state machine here. The view only keeps what is down, to release it when
//!   the keyboard leaves.
//! - **No shortcut controller** (doc 08 §Tabs): the page installs only the
//!   remote-input controllers; global shortcuts still fire first.
//! - **Weak page refs in tasks:** a task holding the page strongly would keep
//!   it alive after the tab is closed, and the engine is cancelled only when
//!   the page's data drops (`EngineSlot`).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gtk4::glib::translate::IntoGlib;
use gtk4::prelude::*;
use gtk4::{cairo, gdk, glib};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::store::model::{SessionConfig, VncOptions};
use crate::transport::credentials::{CredentialManager, secret_types};
use crate::transport::types::TransportState;
use crate::ui::tabs::{
    NO_HOST, credential_manager, current_gen, current_page, filled, page_store, publish_status,
    set_terminal_area, show_connecting_view, show_disconnected, show_error_view, show_failure,
    state,
};
use crate::ui::widgets::set_data;
use crate::vnc::{
    ClientKeyEvent, ClientMouseEvent, VncEnd, VncEngine, VncPixels, VncSession, VncUiEvent,
    X11Event,
};

/// The RFB default (display :0).
pub const DEFAULT_PORT: u16 = 5900;
const ENGINE_KEY: &str = "wayterm-vnc-engine";

/// RFB pointer button bits (RFC 6143 §7.5.5).
const BUTTON_LEFT: u8 = 1;
const BUTTON_MIDDLE: u8 = 2;
const BUTTON_RIGHT: u8 = 4;
const WHEEL_UP: u8 = 8;
const WHEEL_DOWN: u8 = 16;

// ---------------------------------------------------------------------------
// Pure mapping (display-free; unit-tested in tests/vnc_tab_flow.rs)
// ---------------------------------------------------------------------------

/// Where the framebuffer sits inside the widget.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub scale: f64,
    pub off_x: f64,
    pub off_y: f64,
}

/// Fit (`scaling`: aspect-preserving, centered) or center 1:1.
pub fn placement(widget: (i32, i32), fb: (u16, u16), scaling: bool) -> Placement {
    let (w, h) = (f64::from(widget.0.max(0)), f64::from(widget.1.max(0)));
    let (fw, fh) = (f64::from(fb.0), f64::from(fb.1));
    let scale = if scaling && fw > 0.0 && fh > 0.0 {
        (w / fw).min(h / fh)
    } else {
        1.0
    };
    Placement {
        scale,
        off_x: (w - fw * scale) / 2.0,
        off_y: (h - fh * scale) / 2.0,
    }
}

/// Widget coordinates to framebuffer pixels, clamped to the framebuffer so a
/// drag that leaves the picture keeps tracking the edge.
pub fn to_framebuffer(p: &Placement, fb: (u16, u16), x: f64, y: f64) -> (u16, u16) {
    let axis = |v: f64, off: f64, len: u16| -> u16 {
        if len == 0 || p.scale <= 0.0 {
            return 0;
        }
        let pos = ((v - off) / p.scale).floor();
        // NaN-safe: `as` saturates and maps NaN to 0.
        (pos as i64).clamp(0, i64::from(len) - 1) as u16
    };
    (axis(x, p.off_x, fb.0), axis(y, p.off_y, fb.1))
}

/// The RFB button bit for a GDK button number (1 left, 2 middle, 3 right).
pub fn button_bit(gdk_button: u32) -> u8 {
    match gdk_button {
        1 => BUTTON_LEFT,
        2 => BUTTON_MIDDLE,
        3 => BUTTON_RIGHT,
        _ => 0,
    }
}

/// The wheel bit for a vertical scroll delta (GDK: negative = up).
pub fn wheel_bit(dy: f64) -> Option<u8> {
    if dy < 0.0 {
        Some(WHEEL_UP)
    } else if dy > 0.0 {
        Some(WHEEL_DOWN)
    } else {
        None
    }
}

/// Touchpad travel, in surface pixels, that makes one wheel notch.
const NOTCH_PIXELS: f64 = 50.0;

/// The whole wheel notches in one scroll step, negative for up, and the
/// fraction left for the next. Touchpads and high-resolution wheels send many
/// small steps, so each only adds to `carry`; reversing direction drops it.
pub fn wheel_notches(carry: f64, delta: f64, unit: gdk::ScrollUnit) -> (i32, f64) {
    let notches = match unit {
        gdk::ScrollUnit::Surface => delta / NOTCH_PIXELS,
        _ => delta,
    };
    let carry = if carry * notches < 0.0 { 0.0 } else { carry };
    let total = carry + notches;
    // Rounding must not hold a notch back: ten steps of 0.1 are one.
    let whole = (total + 1e-9_f64.copysign(total)).trunc();
    (whole as i32, total - whole)
}

/// `mask` with `bit` set or cleared.
pub fn apply_button(mask: u8, bit: u8, down: bool) -> u8 {
    if down { mask | bit } else { mask & !bit }
}

/// Scaling and view-only from the row; no options means scaled and
/// interactive.
pub fn effective_options(session: &SessionConfig) -> (bool, bool) {
    session.vnc_options.as_ref().map_or(
        (true, false),
        |VncOptions {
             scaling, view_only, ..
         }| { (*scaling, *view_only) },
    )
}

/// The page state an engine event implies, if any. A requested cancel is a
/// clean disconnect; any other end is an error.
pub fn state_for(event: &VncUiEvent) -> Option<TransportState> {
    match event {
        VncUiEvent::Ended(VncEnd::Cancelled) => Some(TransportState::Disconnected),
        VncUiEvent::Ended(VncEnd::Failed(reason)) => Some(TransportState::Error(reason.clone())),
        _ => None,
    }
}

/// Copy `src` (row-major, `width` pixels per row) into a cairo `RGB24` buffer
/// with row pitch `stride` bytes. Short buffers copy what fits.
pub fn blit_rows(src: &[u32], width: usize, dst: &mut [u8], stride: usize) {
    if width == 0 || stride == 0 {
        return;
    }
    for (row, out) in src.chunks(width).zip(dst.chunks_mut(stride)) {
        let (pixels, _) = out.as_chunks_mut::<4>();
        for (pixel, bytes) in row.iter().zip(pixels) {
            *bytes = pixel.to_ne_bytes();
        }
    }
}

// ---------------------------------------------------------------------------
// The view: framebuffer -> cairo, widget input -> engine
// ---------------------------------------------------------------------------

type Sink = Box<dyn Fn(X11Event) -> bool>;

/// Everything the draw and input handlers share. Input goes through `sink`
/// (the engine's `VncInput` in production, a spy in tests).
pub(crate) struct View {
    pixels: Arc<Mutex<VncPixels>>,
    sink: Sink,
    scaling: bool,
    view_only: bool,
    fb: Cell<(u16, u16)>,
    widget_size: Cell<(i32, i32)>,
    pointer: Cell<(f64, f64)>,
    buttons: Cell<u8>,
    /// The keys down on the remote, by hardware keycode: the keysym sent for
    /// each.
    held: RefCell<HashMap<u32, u32>>,
    /// The part of a wheel notch scrolled so far ([`wheel_notches`]).
    wheel_carry: Cell<f64>,
    surface: RefCell<Option<cairo::ImageSurface>>,
    scratch: RefCell<Vec<u32>>,
}

impl View {
    pub(crate) fn new(
        pixels: Arc<Mutex<VncPixels>>,
        sink: Sink,
        scaling: bool,
        view_only: bool,
    ) -> Rc<Self> {
        let fb = lock(&pixels).dims();
        Rc::new(Self {
            pixels,
            sink,
            scaling,
            view_only,
            fb: Cell::new(fb),
            widget_size: Cell::new((0, 0)),
            pointer: Cell::new((0.0, 0.0)),
            buttons: Cell::new(0),
            held: RefCell::default(),
            wheel_carry: Cell::new(0.0),
            surface: RefCell::default(),
            scratch: RefCell::default(),
        })
    }

    /// The desktop changed size; the surface is rebuilt on the next draw.
    pub(crate) fn resolved(&self, width: u16, height: u16) {
        self.fb.set((width, height));
    }

    /// Queue `event` unless the tab is view-only.
    fn forward(&self, event: X11Event) -> bool {
        !self.view_only && (self.sink)(event)
    }

    fn key(&self, keysym: u32, down: bool) -> bool {
        self.forward(X11Event::KeyEvent(ClientKeyEvent {
            keycode: keysym,
            down,
        }))
    }

    fn key_pressed(&self, keycode: u32, keysym: u32) -> bool {
        let before = self.held.borrow().get(&keycode).copied();
        // An autorepeat under another modifier carries another keysym: what
        // the key went down with comes up first.
        if let Some(before) = before.filter(|&before| before != keysym) {
            self.key(before, false);
        }
        let sent = self.key(keysym, true);
        if sent {
            self.held.borrow_mut().insert(keycode, keysym);
        }
        sent
    }

    /// The server needs the keysym that went down, but a release's `keysym`
    /// follows the modifiers held by now ('@' can come up as 'q').
    fn key_released(&self, keycode: u32, keysym: u32) {
        let held = self.held.borrow_mut().remove(&keycode);
        self.key(held.unwrap_or(keysym), false);
    }

    /// The keyboard left the desktop, so no release will reach it: let go of
    /// every key and button held on the remote.
    fn release_held(&self) {
        for keysym in self.held.take().into_values() {
            self.key(keysym, false);
        }
        if self.buttons.replace(0) != 0 {
            let (x, y) = self.pointer.get();
            self.send_pointer(x, y, 0);
        }
    }

    fn send_pointer(&self, x: f64, y: f64, buttons: u8) -> bool {
        self.pointer.set((x, y));
        let p = placement(self.widget_size.get(), self.fb.get(), self.scaling);
        let (px, py) = to_framebuffer(&p, self.fb.get(), x, y);
        self.forward(X11Event::PointerEvent(ClientMouseEvent {
            position_x: px,
            position_y: py,
            bottons: buttons,
        }))
    }

    fn moved(&self, x: f64, y: f64) -> bool {
        self.send_pointer(x, y, self.buttons.get())
    }

    fn button(&self, gdk_button: u32, down: bool, x: f64, y: f64) -> bool {
        let mask = apply_button(self.buttons.get(), button_bit(gdk_button), down);
        self.buttons.set(mask);
        self.send_pointer(x, y, mask)
    }

    /// A wheel notch is a press and release of its button bit. `true` if the
    /// step was for the desktop, whether or not it completed a notch.
    fn scrolled(&self, dy: f64, unit: gdk::ScrollUnit) -> bool {
        if self.view_only {
            return false;
        }
        let (notches, rest) = wheel_notches(self.wheel_carry.get(), dy, unit);
        self.wheel_carry.set(rest);
        if let Some(bit) = wheel_bit(f64::from(notches)) {
            let (x, y) = self.pointer.get();
            let held = self.buttons.get();
            for _ in 0..notches.unsigned_abs() {
                self.send_pointer(x, y, held | bit);
                self.send_pointer(x, y, held);
            }
        }
        dy != 0.0
    }

    /// Paint the framebuffer onto `cr`, a `width` x `height` target.
    pub(crate) fn paint(&self, cr: &cairo::Context, width: i32, height: i32) {
        self.widget_size.set((width, height));
        cr.set_source_rgb(0.0, 0.0, 0.0);
        let _ = cr.paint();
        let Some(surface) = self.refresh_surface() else {
            return;
        };
        let p = placement((width, height), self.fb.get(), self.scaling);
        cr.translate(p.off_x, p.off_y);
        cr.scale(p.scale, p.scale);
        if cr.set_source_surface(&surface, 0.0, 0.0).is_ok() {
            // Scaling samples past the border; without Pad the outer pixels
            // blend with transparent and the picture gets dark edges.
            cr.source().set_extend(cairo::Extend::Pad);
            cr.rectangle(
                0.0,
                0.0,
                f64::from(surface.width()),
                f64::from(surface.height()),
            );
            let _ = cr.fill();
        }
    }

    /// Snapshot the engine's pixels into the cached surface (recreated when
    /// the desktop size changes). The pixel lock is held only for the copy
    /// into the reusable scratch buffer.
    fn refresh_surface(&self) -> Option<cairo::ImageSurface> {
        let mut scratch = self.scratch.borrow_mut();
        let dims = {
            let pixels = lock(&self.pixels);
            pixels.write_snapshot(&mut scratch);
            pixels.dims()
        };
        self.fb.set(dims);
        let (w, h) = (usize::from(dims.0), usize::from(dims.1));
        if w == 0 || h == 0 {
            return None;
        }
        let mut cached = self.surface.borrow_mut();
        if cached
            .as_ref()
            .is_none_or(|s| (s.width(), s.height()) != (i32::from(dims.0), i32::from(dims.1)))
        {
            *cached = cairo::ImageSurface::create(
                cairo::Format::Rgb24,
                i32::from(dims.0),
                i32::from(dims.1),
            )
            .ok();
        }
        let surface = cached.as_mut()?;
        let stride = usize::try_from(surface.stride()).ok()?;
        surface.flush();
        {
            let mut dst = surface.data().ok()?;
            blit_rows(&scratch, w, &mut dst, stride);
        }
        surface.mark_dirty();
        Some(surface.clone())
    }
}

fn lock(pixels: &Mutex<VncPixels>) -> std::sync::MutexGuard<'_, VncPixels> {
    // A poisoned buffer is still a valid picture.
    pixels.lock().unwrap_or_else(|e| e.into_inner())
}

/// The drawing area with its draw handler and the input controllers. No
/// shortcut controller: the remote desktop keeps its keys (doc 08 §Tabs).
pub(crate) fn build_area(view: &Rc<View>) -> gtk4::DrawingArea {
    let area = gtk4::DrawingArea::new();
    area.set_hexpand(true);
    area.set_vexpand(true);
    area.set_focusable(true);
    area.set_focus_on_click(true);

    let v = view.clone();
    area.set_draw_func(move |_, cr, w, h| v.paint(cr, w, h));
    let v = view.clone();
    area.connect_resize(move |_, w, h| v.widget_size.set((w, h)));

    let keys = gtk4::EventControllerKey::new();
    let v = view.clone();
    keys.connect_key_pressed(move |_, key, code, _| propagation(v.key_pressed(code, keysym(key))));
    let v = view.clone();
    keys.connect_key_released(move |_, key, code, _| v.key_released(code, keysym(key)));
    area.add_controller(keys);

    // GTK sends no releases to a widget that lost the keyboard, to another
    // widget or to another window.
    let keyboard = gtk4::EventControllerFocus::new();
    let v = view.clone();
    keyboard.connect_leave(move |_| v.release_held());
    area.add_controller(keyboard);

    let motion = gtk4::EventControllerMotion::new();
    let v = view.clone();
    motion.connect_motion(move |_, x, y| {
        v.moved(x, y);
    });
    area.add_controller(motion);

    // Button 0 = every button.
    let click = gtk4::GestureClick::new();
    click.set_button(0);
    let v = view.clone();
    let focus = area.downgrade();
    click.connect_pressed(move |gesture, _, x, y| {
        if let Some(area) = focus.upgrade() {
            area.grab_focus();
        }
        v.button(gesture.current_button(), true, x, y);
    });
    let v = view.clone();
    click.connect_released(move |gesture, _, x, y| {
        v.button(gesture.current_button(), false, x, y);
    });
    area.add_controller(click);

    let scroll = gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::VERTICAL);
    let v = view.clone();
    scroll.connect_scroll(move |scroll, _, dy| propagation(v.scrolled(dy, scroll.unit())));
    area.add_controller(scroll);
    area
}

/// GDK keyvals are X11 keysyms; the glib value is the keysym itself.
fn keysym(key: gdk::Key) -> u32 {
    key.into_glib()
}

fn propagation(handled: bool) -> glib::Propagation {
    if handled {
        glib::Propagation::Stop
    } else {
        glib::Propagation::Proceed
    }
}

// ---------------------------------------------------------------------------
// Connect flow
// ---------------------------------------------------------------------------

/// Owns the page's engine; dropping it (page finalized, or replaced by a
/// retry) cancels the engine, which closes the socket and ends its task.
struct EngineSlot(RefCell<Option<VncEngine>>);

impl Drop for EngineSlot {
    fn drop(&mut self) {
        if let Some(engine) = self.0.get_mut().take() {
            engine.cancel();
        }
    }
}

/// Cancel the page's current engine, if any.
fn retire_engine(page: &gtk4::Widget) {
    set_data(page, ENGINE_KEY, Rc::new(EngineSlot(RefCell::default())));
}

enum Dial {
    /// The password prompt was cancelled, or the attempt was.
    Cancelled,
    Failed(String),
    Ready(VncEngine),
}

/// Resolve the password, then handshake and start the engine. Blocks on the
/// prompt, so it runs on the blocking pool inside the runtime. The tab can be
/// closed or retried at any point of that: once `attempt` is cancelled, no
/// prompt is raised, no connection opened and no engine started, and a
/// handshake under way is dropped with its socket.
fn dial(creds: &CredentialManager, attempt: &CancellationToken, host: &str, port: u16) -> Dial {
    let saved = creds
        .lookup_saved(secret_types::VNC_PASSWORD)
        .map(|saved| saved.secret);
    if attempt.is_cancelled() {
        return Dial::Cancelled;
    }
    let password = saved.or_else(|| creds.ask(secret_types::VNC_PASSWORD));
    let Some(password) = password.filter(|_| !attempt.is_cancelled()) else {
        return Dial::Cancelled;
    };
    let connected =
        tokio::runtime::Handle::current().block_on(attempt.run_until_cancelled(async {
            VncSession::connect(host, port, Some(password))
                .await
                .map(|session| (!attempt.is_cancelled()).then(|| session.spawn()))
        }));
    match connected {
        Some(Ok(Some(engine))) => Dial::Ready(engine),
        Some(Ok(None)) | None => Dial::Cancelled,
        Some(Err(err)) => Dial::Failed(err.to_string()),
    }
}

/// Start (or retry) the VNC connect for `page`; `generation` is the attempt
/// generation `start_connect` just bumped.
pub(crate) fn start(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &Rc<SessionConfig>,
    generation: u64,
) {
    retire_engine(page);
    let Some(host) = filled(&session.host) else {
        return show_error_view(notebook, page, session, NO_HOST);
    };
    let host = host.to_string();
    let port = session.port.unwrap_or(DEFAULT_PORT);
    show_connecting_view(page, &host, port);
    publish_status(page, TransportState::Connecting, &host, port);

    let creds = credential_manager(session.id, &session.name, page_store(page).as_deref());
    let attempt = state(page).attempt.borrow().clone();
    let dial_host = host.clone();
    let task = tokio::task::spawn_blocking(move || dial(&creds, &attempt, &dial_host, port));

    let (notebook, page, session) = (notebook.clone(), page.clone(), session.clone());
    glib::MainContext::default().spawn_local(async move {
        let result = task.await;
        if current_gen(&page) != generation {
            // Superseded: a late engine must not leak its socket.
            if let Ok(Dial::Ready(engine)) = result {
                engine.cancel();
            }
            return;
        }
        let error = match result {
            Ok(Dial::Ready(engine)) => {
                return attach(&notebook, &page, &session, engine, generation);
            }
            Ok(Dial::Cancelled) => return show_disconnected(&page, &host, port),
            Ok(Dial::Failed(error)) => error,
            Err(join_err) => format!("connect task failed: {join_err}"),
        };
        show_failure(&notebook, &page, &session, &error, &host, port);
    });
}

/// Show the framebuffer and pump engine events into the page.
fn attach(
    notebook: &gtk4::Notebook,
    page: &gtk4::Widget,
    session: &Rc<SessionConfig>,
    mut engine: VncEngine,
    generation: u64,
) {
    // The host as `start` dialed it.
    let host = filled(&session.host).unwrap_or_default().to_string();
    let port = session.port.unwrap_or(DEFAULT_PORT);
    let (scaling, view_only) = effective_options(session);
    let input = engine.input.clone();
    let view = View::new(
        engine.pixels.clone(),
        Box::new(move |event| input.send(event)),
        scaling,
        view_only,
    );
    let area = build_area(&view);
    set_terminal_area(page, &area);
    // As `focus_after_connect` does for terminals: the keyboard moves only
    // for a connect the user asked for, and only onto the tab in view.
    let requested = state(page).focus_on_connect.replace(false);
    if requested && current_page(notebook).as_ref() == Some(page) {
        area.grab_focus();
    }

    // The slot keeps the handle (and with it, cancel-on-drop); the receiver
    // moves to the pump, leaving a closed placeholder behind.
    let mut events = std::mem::replace(&mut engine.events, mpsc::channel(1).1);
    set_data(
        page,
        ENGINE_KEY,
        Rc::new(EngineSlot(RefCell::new(Some(engine)))),
    );
    publish_status(page, TransportState::Connected, &host, port);

    let (notebook, weak_page, session) = (notebook.clone(), page.downgrade(), session.clone());
    glib::MainContext::default().spawn_local(async move {
        while let Some(event) = events.recv().await {
            let Some(page) = weak_page.upgrade() else {
                return;
            };
            if current_gen(&page) != generation {
                return;
            }
            match &event {
                VncUiEvent::Dirtied => area.queue_draw(),
                VncUiEvent::Resolved(w, h) => {
                    view.resolved(*w, *h);
                    area.queue_draw();
                }
                VncUiEvent::Bell => area.error_bell(),
                VncUiEvent::Clipboard(text) => {
                    if let Some(display) = gdk::Display::default() {
                        display.clipboard().set_text(text);
                    }
                }
                VncUiEvent::Ended(end) => {
                    match end {
                        VncEnd::Cancelled => show_disconnected(&page, &host, port),
                        VncEnd::Failed(reason) => {
                            show_failure(&notebook, &page, &session, reason, &host, port)
                        }
                    }
                    return;
                }
            }
        }
    });
}

/// The loopback RFB server of the wire tests, so checks here can connect a
/// real engine.
#[cfg(test)]
#[path = "../../../tests/common/vnc.rs"]
mod vnc_mock;

/// The steps of a connect, without widgets.
#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};
    use zeroize::Zeroizing;

    use super::vnc_mock::{MockConfig, MockServer};
    use super::*;
    use crate::transport::credentials::PromptSource;
    use crate::vnc::client::HANDSHAKE_TIMEOUT;

    /// A runtime, entered as the blocking pool's threads are, and a server.
    fn server() -> (tokio::runtime::Runtime, MockServer) {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let server = runtime.block_on(MockServer::start(MockConfig::default()));
        (runtime, server)
    }

    /// A credential chain that is only a prompt, which runs `answer`.
    fn prompting(answer: impl Fn() + Send + Sync + 'static) -> CredentialManager {
        CredentialManager::new(vec![Box::new(PromptSource::new(Arc::new(move |_, _| {
            answer();
            Some(Zeroizing::default())
        })))])
    }

    #[test]
    fn a_cancelled_attempt_raises_no_prompt() {
        let (runtime, server) = server();
        let _entered = runtime.enter();
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let creds = prompting(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let attempt = CancellationToken::new();
        attempt.cancel();

        let result = dial(&creds, &attempt, "127.0.0.1", server.port());
        assert_eq!(asked.load(Ordering::SeqCst), 0, "prompted");
        assert_eq!(server.connections(), 0, "connected");
        assert!(matches!(result, Dial::Cancelled));
    }

    #[test]
    fn an_attempt_cancelled_at_the_prompt_opens_no_connection() {
        let (runtime, server) = server();
        let _entered = runtime.enter();
        let attempt = CancellationToken::new();
        let closed = attempt.clone();
        let creds = prompting(move || closed.cancel());

        let result = dial(&creds, &attempt, "127.0.0.1", server.port());
        assert_eq!(server.connections(), 0, "connected");
        assert!(matches!(result, Dial::Cancelled));
    }

    #[test]
    fn an_attempt_cancelled_during_the_handshake_starts_no_engine() {
        let (runtime, server) = server();
        let _entered = runtime.enter();
        let attempt = CancellationToken::new();
        // A relay that cancels before the client has heard from the server.
        let (closed, upstream) = (attempt.clone(), server.addr);
        let relay = runtime
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("bind");
        let port = relay.local_addr().expect("address").port();
        runtime.spawn(async move {
            let (mut client, _) = relay.accept().await.expect("accept");
            closed.cancel();
            let mut server = TcpStream::connect(upstream).await.expect("connect");
            let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
        });

        let result = dial(&prompting(|| {}), &attempt, "127.0.0.1", port);
        assert!(matches!(result, Dial::Cancelled), "started an engine");
    }

    #[test]
    fn cancelling_an_attempt_closes_a_handshake_under_way() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _entered = runtime.enter();
        let attempt = CancellationToken::new();
        let closed = attempt.clone();
        // A server that accepts and never answers.
        let listener = runtime
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("bind");
        let port = listener.local_addr().expect("address").port();
        let silent = runtime.spawn(async move {
            let (mut client, _) = listener.accept().await.expect("accept");
            closed.cancel();
            client.read_to_end(&mut Vec::new()).await
        });

        let started = Instant::now();
        let result = dial(&prompting(|| {}), &attempt, "127.0.0.1", port);
        let took = started.elapsed();
        assert!(took < HANDSHAKE_TIMEOUT / 3, "took {took:?}");
        assert!(matches!(result, Dial::Cancelled));
        runtime
            .block_on(async { tokio::time::timeout(HANDSHAKE_TIMEOUT / 3, silent).await })
            .expect("the connection is still open")
            .expect("server task")
            .expect("read");
    }
}

/// Widget checks; they need a display and run from `ui::gtk_tests`.
#[cfg(test)]
pub(in crate::ui) mod gtk_tests {
    use std::time::{Duration, Instant};

    use super::vnc_mock::{MockConfig, MockServer};
    use super::*;
    use crate::hotkeys::engine::focus_within;
    use crate::store::model::SessionType;
    use crate::ui::tabs::{SessionTab, page_content};

    /// A VNC tab for `host`:`port` added to `notebook`, not connected yet.
    fn vnc_page(
        notebook: &gtk4::Notebook,
        host: &str,
        port: u16,
    ) -> (gtk4::Widget, Rc<SessionConfig>) {
        let session = Rc::new(SessionConfig {
            id: 1,
            name: "desk".into(),
            session_type: SessionType::VNC,
            host: Some(host.into()),
            port: Some(port),
            ..Default::default()
        });
        let page = page_content(&session);
        notebook.append_page(&page, None::<&gtk4::Widget>);
        (page, session)
    }

    /// A running engine, as `dial` hands one to `attach`.
    fn connect(runtime: &tokio::runtime::Runtime, server: &MockServer) -> VncEngine {
        runtime.block_on(async {
            let session = VncSession::connect("127.0.0.1", server.port(), None).await;
            session.expect("connect").spawn()
        })
    }

    /// Run what the main loop already has queued.
    fn settle() {
        let context = glib::MainContext::default();
        while context.iteration(false) {}
    }

    /// Run the main loop until `done`, for what arrives from elsewhere.
    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "no sign of {what}");
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// End the pages' engines and let their event pumps finish.
    fn retire(pages: &[&gtk4::Widget]) {
        pages.iter().for_each(|page| retire_engine(page));
        wait_until("the engines ending", || {
            pages.iter().all(|page| {
                SessionTab::page_status(page)
                    .is_some_and(|status| status.state == TransportState::Disconnected)
            })
        });
    }

    /// A connect takes the keyboard for its desktop only on the current tab:
    /// one that finishes in the background leaves it where the user types.
    pub(in crate::ui) fn a_background_connect_leaves_the_keyboard_alone() {
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _entered = runtime.enter();
        let server = runtime.block_on(MockServer::start(MockConfig::default()));

        let notebook = gtk4::Notebook::new();
        // Stands in for the session tree, which holds focus after a
        // double-click.
        let tree = gtk4::Entry::new();
        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        root.append(&tree);
        root.append(&notebook);
        let window = gtk4::Window::new();
        window.set_child(Some(&root));
        // Stands in for the terminal of the tab in use.
        let shell = gtk4::Entry::new();
        notebook.append_page(&shell, None::<&gtk4::Widget>);
        let (background, background_session) = vnc_page(&notebook, "127.0.0.1", server.port());
        let (current, current_session) = vnc_page(&notebook, "127.0.0.1", server.port());
        window.present();
        settle();

        let finish = |page: &gtk4::Widget, session: &Rc<SessionConfig>| {
            // As `start_connect` leaves it for a connect the user asked for.
            state(page).focus_on_connect.set(true);
            let engine = connect(&runtime, &server);
            attach(&notebook, page, session, engine, current_gen(page));
        };

        notebook.set_current_page(Some(0));
        shell.grab_focus();
        finish(&background, &background_session);
        assert!(
            focus_within(&shell),
            "a background connect took the keyboard"
        );

        notebook.set_current_page(Some(2));
        tree.grab_focus();
        finish(&current, &current_session);
        let desktop = current.first_child().expect("the desktop");
        assert!(focus_within(&desktop), "the current tab's desktop");

        retire(&[&background, &current]);
        window.destroy();
    }

    /// Stray spaces around a saved host are not dialed, so the connected tab's
    /// status does not carry them either.
    pub(in crate::ui) fn a_connected_tab_names_the_host_as_dialed() {
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _entered = runtime.enter();
        let server = runtime.block_on(MockServer::start(MockConfig::default()));

        let notebook = gtk4::Notebook::new();
        let (page, session) = vnc_page(&notebook, "  127.0.0.1 ", server.port());
        let engine = connect(&runtime, &server);
        attach(&notebook, &page, &session, engine, current_gen(&page));

        let status = SessionTab::page_status(&page).expect("a session tab");
        assert_eq!(status.state, TransportState::Connected);
        assert_eq!(status.host, "127.0.0.1");
        retire(&[&page]);
    }

    /// The controller of type `T` on `area`.
    fn controller<T: IsA<glib::Object>>(area: &gtk4::DrawingArea) -> T {
        let controllers = area.observe_controllers();
        (0..controllers.n_items())
            .filter_map(|i| controllers.item(i))
            .find_map(|c| c.downcast::<T>().ok())
            .expect("the controller")
    }

    /// The key releases, sorted, and the pointer events' button masks sent
    /// since the last call.
    fn released(seen: &RefCell<Vec<X11Event>>) -> (Vec<u32>, Vec<u8>) {
        let (mut keys, mut masks) = (Vec::new(), Vec::new());
        for event in seen.borrow_mut().drain(..) {
            match event {
                X11Event::KeyEvent(key) if !key.down => keys.push(key.keycode),
                X11Event::PointerEvent(pointer) => masks.push(pointer.bottons),
                _ => {}
            }
        }
        keys.sort_unstable();
        (keys, masks)
    }

    /// Keys and buttons held on the remote are let go when the desktop loses
    /// the keyboard, to another widget, window or tab.
    pub(in crate::ui) fn losing_focus_releases_what_is_held() {
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
        let (view, seen) = spy_view(false, red_4x2());
        let area = build_area(&view);
        let entry = gtk4::Entry::new();
        let notebook = gtk4::Notebook::new();
        notebook.append_page(&area, None::<&gtk4::Widget>);
        notebook.append_page(&gtk4::Label::new(None), None::<&gtk4::Widget>);
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.append(&notebook);
        root.append(&entry);
        let window = gtk4::Window::new();
        window.set_child(Some(&root));
        window.present();
        settle();

        let keys: gtk4::EventControllerKey = controller(&area);
        let none = gdk::ModifierType::empty();
        let press = |key: gdk::Key, code: u32| {
            let sym = keysym(key);
            assert!(keys.emit_by_name::<bool>("key-pressed", &[&sym, &code, &none]));
        };
        let release = |key: gdk::Key, code: u32| {
            keys.emit_by_name::<()>("key-released", &[&keysym(key), &code, &none]);
        };
        let mut held = [gdk::Key::Control_L, gdk::Key::Alt_L].map(keysym);
        held.sort_unstable();

        area.grab_focus();
        press(gdk::Key::Control_L, 37);
        press(gdk::Key::Alt_L, 64);
        press(gdk::Key::a, 38);
        release(gdk::Key::a, 38);
        view.button(1, true, 2.0, 1.0);
        released(&seen);
        entry.grab_focus();
        assert_eq!(released(&seen), (held.to_vec(), vec![0]), "another widget");

        area.grab_focus();
        entry.grab_focus();
        assert_eq!(released(&seen), (vec![], vec![]), "nothing left to let go");

        // A tab switch, with nothing on the other tab to take the keyboard.
        area.grab_focus();
        press(gdk::Key::Control_L, 37);
        released(&seen);
        notebook.set_current_page(Some(1));
        // GTK takes the focus off a hidden widget with the next frame.
        wait_until("the hidden desktop losing the keyboard", || {
            !area.has_focus()
        });
        assert_eq!(
            released(&seen),
            (vec![keysym(gdk::Key::Control_L)], vec![]),
            "another tab"
        );
        notebook.set_current_page(Some(0));
        settle();

        // As with Alt+Tab: the window loses the keyboard, the desktop stays
        // its focus widget.
        area.grab_focus();
        wait_until("the window being active", || window.is_active());
        press(gdk::Key::Alt_L, 64);
        released(&seen);
        let other = gtk4::Window::new();
        other.present();
        wait_until("the window losing the keyboard", || !window.is_active());
        settle();
        assert_eq!(
            released(&seen),
            (vec![keysym(gdk::Key::Alt_L)], vec![]),
            "another window"
        );
        other.destroy();
        window.destroy();
    }

    /// A release carries the keysym its press sent, whatever the key stands
    /// for by the time it comes up.
    pub(in crate::ui) fn a_release_carries_the_keysym_of_its_press() {
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
        let (view, seen) = spy_view(false, red_4x2());
        let area = build_area(&view);
        let keys: gtk4::EventControllerKey = controller(&area);
        let none = gdk::ModifierType::empty();
        let press = |key: gdk::Key, code: u32| {
            let sym = keysym(key);
            assert!(keys.emit_by_name::<bool>("key-pressed", &[&sym, &code, &none]));
        };
        let release = |key: gdk::Key, code: u32| {
            keys.emit_by_name::<()>("key-released", &[&keysym(key), &code, &none]);
        };
        let sent = || -> Vec<(u32, bool)> {
            seen.borrow_mut()
                .drain(..)
                .filter_map(|event| match event {
                    X11Event::KeyEvent(key) => Some((key.keycode, key.down)),
                    _ => None,
                })
                .collect()
        };
        let (at, exclam, one) = (gdk::Key::at, gdk::Key::exclam, gdk::Key::_1);
        let (at_sym, exclam_sym, one_sym) = (keysym(at), keysym(exclam), keysym(one));

        // AltGr let go before Q: '@' went down, the key comes up as 'q'.
        press(at, 24);
        release(gdk::Key::q, 24);
        assert_eq!(sent(), [(at_sym, true), (at_sym, false)]);

        // An autorepeat after Shift went down is another keysym for the same
        // key: what it went down with comes up first.
        press(one, 10);
        press(one, 10);
        press(exclam, 10);
        release(one, 10);
        assert_eq!(
            sent(),
            [
                (one_sym, true),
                (one_sym, true),
                (one_sym, false),
                (exclam_sym, true),
                (exclam_sym, false)
            ]
        );

        // A key that went down elsewhere comes up as GTK names it.
        release(one, 11);
        assert_eq!(sent(), [(one_sym, false)]);
    }

    /// Touchpads and high-resolution wheels send many small steps: they add
    /// up to notches, a press and release of the wheel's button for each.
    pub(in crate::ui) fn small_scroll_steps_add_up_to_wheel_notches() {
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();
        let (view, seen) = spy_view(false, red_4x2());
        let area = build_area(&view);
        let scroll: gtk4::EventControllerScroll = controller(&area);
        let step = |dy: f64| scroll.emit_by_name::<bool>("scroll", &[&0.0f64, &dy]);
        let masks = || released(&seen).1;

        for _ in 0..7 {
            assert!(step(0.125), "kept for the desktop");
        }
        assert_eq!(masks(), [0u8; 0], "less than a notch");
        assert!(step(0.125));
        assert_eq!(masks(), [WHEEL_DOWN, 0], "eight eighths are one notch");
        assert!(step(-2.0));
        assert_eq!(masks(), [WHEEL_UP, 0, WHEEL_UP, 0], "two notches up");
    }

    fn spy_view(
        view_only: bool,
        pixels: Arc<Mutex<VncPixels>>,
    ) -> (Rc<View>, Rc<RefCell<Vec<X11Event>>>) {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let sink = seen.clone();
        let view = View::new(
            pixels,
            Box::new(move |event| {
                sink.borrow_mut().push(event);
                true
            }),
            true,
            view_only,
        );
        (view, seen)
    }

    fn red_4x2() -> Arc<Mutex<VncPixels>> {
        let mut px = VncPixels::new(4, 2);
        // BGRA wire order: pure red.
        let bytes: Vec<u8> = (0..8).flat_map(|_| [0, 0, 255, 0]).collect();
        px.write_rect((0, 0, 4, 2), &bytes).expect("write");
        Arc::new(Mutex::new(px))
    }

    pub(in crate::ui) fn vnc_view_draws_and_routes_input() {
        // GLib criticals abort instead of scrolling by.
        let _fatal = crate::ui::gtk_tests::FatalWarnings::new();

        let (view, seen) = spy_view(false, red_4x2());
        let area = build_area(&view);
        assert!(area.is_focusable());
        let controllers = area.observe_controllers();
        let kinds: Vec<String> = (0..controllers.n_items())
            .filter_map(|i| controllers.item(i))
            .map(|c| c.type_().name().to_string())
            .collect();
        for expected in [
            "GtkEventControllerKey",
            "GtkEventControllerMotion",
            "GtkGestureClick",
            "GtkEventControllerScroll",
        ] {
            assert!(
                kinds.iter().any(|k| k == expected),
                "{expected} in {kinds:?}"
            );
        }
        assert!(
            !kinds.iter().any(|k| k.contains("Shortcut")),
            "no shortcut controller: {kinds:?}"
        );

        // Draw: an 8x4 target scales the 4x2 desktop by 2; every pixel red.
        let target = cairo::ImageSurface::create(cairo::Format::Rgb24, 8, 4).expect("surface");
        {
            let cr = cairo::Context::new(&target).expect("context");
            view.paint(&cr, 8, 4);
        }
        target.flush();
        let mut target = target;
        let stride = target.stride() as usize;
        let data = target.data().expect("data");
        for y in 0..4 {
            for x in 0..8 {
                let at = y * stride + x * 4;
                let word = u32::from_ne_bytes(data[at..at + 4].try_into().unwrap());
                assert_eq!(word & 0x00FF_FFFF, 0x00FF_0000, "pixel ({x},{y})");
            }
        }
        drop(data);

        // Input reaches the sink through the real key controller.
        let key = (0..controllers.n_items())
            .filter_map(|i| controllers.item(i))
            .find_map(|c| c.downcast::<gtk4::EventControllerKey>().ok())
            .expect("key controller");
        let sym: u32 = keysym(gdk::Key::a);
        let handled: bool =
            key.emit_by_name("key-pressed", &[&sym, &0u32, &gdk::ModifierType::empty()]);
        assert!(handled);
        assert!(matches!(
            seen.borrow().as_slice(),
            [X11Event::KeyEvent(ClientKeyEvent { keycode, down: true })] if *keycode == sym
        ));
        assert!(view.moved(2.0, 2.0));
        assert!(matches!(
            seen.borrow().last(),
            Some(X11Event::PointerEvent(ClientMouseEvent {
                position_x: 1,
                position_y: 1,
                bottons: 0
            }))
        ));

        // View-only drops everything, and says so.
        let (view, seen) = spy_view(true, red_4x2());
        assert!(!view.key(sym, true));
        assert!(!view.moved(1.0, 1.0));
        assert!(!view.button(1, true, 1.0, 1.0));
        assert!(!view.scrolled(-1.0, gdk::ScrollUnit::Wheel));
        assert!(seen.borrow().is_empty());

        // A mid-session resize rebuilds the surface without a hiccup.
        let pixels = red_4x2();
        let (view, _) = spy_view(false, pixels.clone());
        let scratch = cairo::ImageSurface::create(cairo::Format::Rgb24, 8, 8).expect("surface");
        let cr = cairo::Context::new(&scratch).expect("context");
        view.paint(&cr, 8, 8);
        lock(&pixels).resize(6, 6);
        view.resolved(6, 6);
        view.paint(&cr, 8, 8);
    }
}
