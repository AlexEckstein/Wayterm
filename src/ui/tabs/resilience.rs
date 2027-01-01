//! Confirm-before-close, the reconnect prompt, and the `reconnect` /
//! `disconnect` window actions (doc 03 §Lifecycle).
//!
//! The policy lives in [`crate::transport::reconnect`]; this is its GTK
//! side. The actions act on a registry of [`LiveTab`]s keyed by tab id (one
//! session can have several tabs open), which the connect flow (`ui::tabs`)
//! fills for every streaming tab; with nothing registered they are no-ops.
//! Disconnect cancels the tab's token: the pump's last act is
//! `transport.disconnect()`, and any reconnect loop sharing the token stops.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use gtk4::prelude::*;
use gtk4::{gio, glib};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::store::SessionStore;
use crate::transport::reconnect::{
    ConfirmFn, ConnectFn, ReconnectDriver, ReconnectOutcome, ReconnectPolicy,
};
use crate::transport::types::{TransportEvent, TransportState};
use crate::ui::widgets::confirm_with_opt_out;

/// Doc 11 action ids (the hotkey engine owns their chords).
pub const RECONNECT_ACTION: &str = "reconnect";
pub const DISCONNECT_ACTION: &str = "disconnect";

/// Settings rows (doc 13 §Settings rows).
pub const CONFIRM_CLOSE_SETTING: &str = "confirm_close";
pub const RECONNECT_ON_DROP_SETTING: &str = "reconnect_on_drop";

/// Settings row (doc 13 §Settings rows): the close warning shows unless this is off.
pub const CONFIRM_CLOSE_NOTICE_SETTING: &str = "confirm_close_notice";

pub const CONFIRM_CLOSE_DETAIL: &str = "Processes may be running — close anyway?";

/// Heads the error of a run that gave up.
const GAVE_UP: &str = "Wayterm has stopped trying because the server refused the sign-in";

/// What a connected tab registers.
#[derive(Clone)]
pub struct LiveTab {
    /// A fresh connect per attempt, so tmux reattaches.
    pub connect: ConnectFn,
    /// The tab's token; closing and Disconnect both fire it.
    pub cancel: CancellationToken,
    /// The last state seen on the tab's state channel.
    pub state: TransportState,
    /// Asks "Reconnect?" about this tab, for a run with `reconnect_on_drop`
    /// off.
    pub prompt: Option<ConfirmFn>,
    /// The tab's state channel, for a run its caller gives none. Weak: the
    /// page holds the only lasting sender.
    pub events: Option<mpsc::WeakUnboundedSender<TransportEvent>>,
}

impl LiveTab {
    pub fn new(connect: ConnectFn, cancel: CancellationToken, state: TransportState) -> Self {
        Self {
            connect,
            cancel,
            state,
            prompt: None,
            events: None,
        }
    }
}

static LIVE_TABS: Mutex<BTreeMap<i64, LiveTab>> = Mutex::new(BTreeMap::new());
/// Tabs with a reconnect loop running (a second activation is a no-op): the
/// run's number and its token, a child of the tab's, so [`stop_reconnect`]
/// ends the run alone while Disconnect and close still reach it.
static RUNNING: Mutex<BTreeMap<i64, (u64, CancellationToken)>> = Mutex::new(BTreeMap::new());
static NEXT_RUN: AtomicU64 = AtomicU64::new(0);
static CONFIRM_CLOSE: AtomicBool = AtomicBool::new(true);
static RECONNECT_ON_DROP: AtomicBool = AtomicBool::new(true);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The two settings, read once at startup.
pub fn install_settings(confirm_close: bool, reconnect_on_drop: bool) {
    CONFIRM_CLOSE.store(confirm_close, Ordering::SeqCst);
    RECONNECT_ON_DROP.store(reconnect_on_drop, Ordering::SeqCst);
}

pub fn confirm_close_setting() -> bool {
    CONFIRM_CLOSE.load(Ordering::SeqCst)
}

pub fn reconnect_on_drop_setting() -> bool {
    RECONNECT_ON_DROP.load(Ordering::SeqCst)
}

/// Auto-reconnect when `reconnect_on_drop` is on, prompt otherwise.
pub fn policy() -> ReconnectPolicy {
    ReconnectPolicy::for_setting(reconnect_on_drop_setting())
}

pub fn register_live_tab(tab_id: i64, tab: LiveTab) {
    lock(&LIVE_TABS).insert(tab_id, tab);
}

/// Register a tab whose transport was just wired (its first connect or a
/// redial), as `Connecting`. An uncancelled token is kept, so a running
/// reconnect loop and the tab keep sharing one; a cancelled one (after
/// Disconnect) is replaced. Returns the tab's token.
pub fn register_connected_tab(tab_id: i64, connect: ConnectFn) -> CancellationToken {
    let mut tabs = lock(&LIVE_TABS);
    let cancel = tabs
        .get(&tab_id)
        .map(|tab| tab.cancel.clone())
        .filter(|cancel| !cancel.is_cancelled())
        .unwrap_or_default();
    tabs.insert(
        tab_id,
        LiveTab::new(connect, cancel.clone(), TransportState::Connecting),
    );
    cancel
}

/// Give a registered tab its "Reconnect?" question. Registering again drops
/// it, so the connect flow sets it with each registration.
pub fn set_reconnect_prompt(tab_id: i64, prompt: ConfirmFn) {
    if let Some(tab) = lock(&LIVE_TABS).get_mut(&tab_id) {
        tab.prompt = Some(prompt);
    }
}

/// Give a registered tab its state channel, as [`set_reconnect_prompt`]
/// does its prompt.
pub fn set_state_channel(tab_id: i64, events: &mpsc::UnboundedSender<TransportEvent>) {
    if let Some(tab) = lock(&LIVE_TABS).get_mut(&tab_id) {
        tab.events = Some(events.downgrade());
    }
}

pub fn unregister_live_tab(tab_id: i64) {
    lock(&LIVE_TABS).remove(&tab_id);
}

pub fn live_tab(tab_id: i64) -> Option<LiveTab> {
    lock(&LIVE_TABS).get(&tab_id).cloned()
}

/// `Disconnected` for a tab that never registered.
pub fn tab_state(tab_id: i64) -> TransportState {
    live_tab(tab_id).map_or(TransportState::Disconnected, |t| t.state)
}

/// Ignored for a tab that is not registered (it may have just closed).
pub fn set_tab_state(tab_id: i64, state: TransportState) {
    if let Some(tab) = lock(&LIVE_TABS).get_mut(&tab_id) {
        tab.state = state;
    }
}

pub fn should_confirm_close_for_tab(tab_id: i64) -> bool {
    crate::transport::reconnect::should_confirm_close(&tab_state(tab_id), confirm_close_setting())
}

/// [`should_confirm_close_for_tab`], unless the warning was silenced with
/// "Do not show me again". Without a store the warning always shows.
pub fn should_show_close_warning(tab_id: i64, store: Option<&SessionStore>) -> bool {
    should_confirm_close_for_tab(tab_id)
        && store.is_none_or(|store| store.flag(CONFIRM_CLOSE_NOTICE_SETTING))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconnectAction {
    Started { tab_id: i64 },
    AlreadyRunning { tab_id: i64 },
    NoLiveTab { tab_id: Option<i64> },
}

impl ReconnectAction {
    pub fn started(self) -> bool {
        matches!(self, Self::Started { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisconnectAction {
    Cancelled { tab_id: i64 },
    NoLiveTab { tab_id: Option<i64> },
}

impl DisconnectAction {
    pub fn cancelled(self) -> bool {
        matches!(self, Self::Cancelled { .. })
    }
}

/// `reconnect`: run a [`ReconnectDriver`] for the tab on its own token.
/// `state_tx` (the tab's state channel) sees `Reconnecting { attempt }`, and
/// `confirm` answers prompt mode; without them the tab's own channel and
/// prompt do.
pub fn activate_reconnect(
    tab_id: Option<i64>,
    state_tx: Option<mpsc::UnboundedSender<TransportEvent>>,
    confirm: Option<ConfirmFn>,
) -> ReconnectAction {
    let Some(id) = tab_id else {
        return ReconnectAction::NoLiveTab { tab_id: None };
    };
    let Some(tab) = live_tab(id) else {
        return ReconnectAction::NoLiveTab { tab_id: Some(id) };
    };
    let confirm = confirm.or_else(|| tab.prompt.clone());
    let state_tx = state_tx.or_else(|| tab.events.as_ref()?.upgrade());
    let run_id = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
    let run_cancel = {
        let mut running = lock(&RUNNING);
        if running.get(&id).is_some_and(|(_, run)| !run.is_cancelled()) {
            return ReconnectAction::AlreadyRunning { tab_id: id };
        }
        // After Disconnect the token is spent; reconnecting gets a fresh one.
        let cancel = match lock(&LIVE_TABS).get_mut(&id) {
            Some(live) if live.cancel.is_cancelled() => {
                live.cancel = CancellationToken::new();
                live.cancel.clone()
            }
            _ => tab.cancel,
        };
        let run_cancel = cancel.child_token();
        running.insert(id, (run_id, run_cancel.clone()));
        run_cancel
    };
    // The driver's own progress events go unwatched: the state channel
    // carries what the UI shows.
    let (events, _) = mpsc::unbounded_channel();
    let run = ReconnectDriver::with_cancel_token(policy(), run_cancel).spawn(
        tab.connect,
        events,
        confirm,
        state_tx.clone(),
    );
    tokio::spawn(async move {
        // Only refused sign-ins exhaust a run, and the tab's error view
        // then says why nothing retries any more (doc 03 §Reconnect).
        if let (Ok(ReconnectOutcome::Exhausted { error, .. }), Some(state_tx)) =
            (run.await, state_tx)
        {
            let _ = state_tx.send(TransportEvent::Error(format!("{GAVE_UP}: {error}")));
        }
        let mut running = lock(&RUNNING);
        // A later run may hold the tab's entry by now.
        if running.get(&id).is_some_and(|(run, _)| *run == run_id) {
            running.remove(&id);
        }
    });
    ReconnectAction::Started { tab_id: id }
}

/// The user started a connect on the tab (Retry, `r`): end its reconnect
/// run, even one waiting out its backoff, so the run's next attempt never
/// replaces the connection the user made (doc 03 §Reconnect). The tab reads
/// as disconnected until that connect is wired, however it ends before then.
/// The tab's token is untouched.
pub fn stop_reconnect(tab_id: i64) {
    if let Some((_, run)) = lock(&RUNNING).remove(&tab_id) {
        run.cancel();
    }
    set_tab_state(tab_id, TransportState::Disconnected);
}

/// A tab's state channel reported `ConnectionLost` (doc 03 §Lifecycle):
/// the tab reads as disconnected and a driver starts on `state_tx`. With
/// `reconnect_on_drop` off it asks, with the tab's prompt, before each
/// attempt; for a tab without one there is nothing to ask with, and no
/// driver starts.
pub fn on_connection_lost(
    tab_id: i64,
    state_tx: mpsc::UnboundedSender<TransportEvent>,
) -> Option<ReconnectAction> {
    set_tab_state(tab_id, TransportState::Disconnected);
    let can_ask = live_tab(tab_id).is_some_and(|tab| tab.prompt.is_some());
    (reconnect_on_drop_setting() || can_ask)
        .then(|| activate_reconnect(Some(tab_id), Some(state_tx), None))
}

/// `disconnect`: cancel the tab's token; the tab stays open.
pub fn activate_disconnect(tab_id: Option<i64>) -> DisconnectAction {
    let Some(id) = tab_id else {
        return DisconnectAction::NoLiveTab { tab_id: None };
    };
    let Some(tab) = live_tab(id) else {
        return DisconnectAction::NoLiveTab { tab_id: Some(id) };
    };
    tab.cancel.cancel();
    set_tab_state(id, TransportState::Disconnected);
    DisconnectAction::Cancelled { tab_id: id }
}

/// Forget everything and restore the default settings (tests).
pub fn reset_registry() {
    lock(&LIVE_TABS).clear();
    lock(&RUNNING).clear();
    install_settings(true, true);
}

/// Cancel and forget a closing tab, so no reconnect loop outlives it.
pub fn teardown_tab(tab_id: i64) {
    if let Some(tab) = live_tab(tab_id) {
        tab.cancel.cancel();
    }
    unregister_live_tab(tab_id);
    lock(&RUNNING).remove(&tab_id);
}

/// Close a tab, asking first when its transport is live
/// ([`should_show_close_warning`]); `close` removes the page. Closing with
/// "Do not show me again" ticked silences the warning in `store`.
pub fn request_close(
    tab_id: i64,
    parent: Option<&gtk4::Window>,
    store: Option<Rc<SessionStore>>,
    close: impl FnOnce() + 'static,
) {
    let close = move || {
        teardown_tab(tab_id);
        close();
    };
    if should_show_close_warning(tab_id, store.as_deref()) {
        confirm_with_opt_out(
            parent,
            "Close this session?",
            CONFIRM_CLOSE_DETAIL,
            "Close",
            move |silence| {
                if let Some(store) = store.filter(|_| silence)
                    && let Err(err) = store.set_setting(CONFIRM_CLOSE_NOTICE_SETTING, "0")
                {
                    tracing::warn!(
                        key = %CONFIRM_CLOSE_NOTICE_SETTING,
                        error = %err,
                        "failed to save setting"
                    );
                }
                close();
            },
        );
    } else {
        close();
    }
}

/// A prompt-mode responder showing an async dialog over `parent` on the GTK
/// thread and answering through a oneshot, so the driver never blocks on
/// GTK. `host` says which tab is asking: several can drop at once. It is
/// called on the GTK thread for each question, so it names where that
/// attempt would go.
pub fn reconnect_prompt(
    host: impl Fn() -> String + Send + Sync + 'static,
    parent: Option<&gtk4::Window>,
) -> ConfirmFn {
    let host = Arc::new(host);
    // Shared, never cloned off the main thread: cloning a weak ref upgrades
    // it.
    let parent = parent.map(|window| Arc::new(glib::SendWeakRef::from(window.downgrade())));
    Arc::new(move |attempt: u32| {
        let (host, parent) = (host.clone(), parent.clone());
        let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
        glib::MainContext::default().invoke(move || {
            let parent = parent.and_then(|parent| parent.upgrade());
            let dialog = gtk4::AlertDialog::builder()
                .message("Connection lost")
                .detail(format!("Reconnect to {}? (attempt {attempt})", host()))
                .modal(true)
                .build();
            dialog.set_buttons(&["No", "Reconnect"]);
            // The question comes unasked, maybe while the user types in the
            // terminal: neither Enter nor Space may accept it.
            dialog.set_cancel_button(0);
            dialog.set_default_button(0);
            dialog.choose(parent.as_ref(), gio::Cancellable::NONE, move |answer| {
                let _ = tx.send(matches!(answer, Ok(1)));
            });
        });
        Box::pin(async move { rx.await.unwrap_or(false) })
    })
}

/// Add `win.reconnect` and `win.disconnect`, acting on the tab that
/// `current_tab_id` names. They are added to the window itself: a
/// separate "win" action group would hide every other `win.*` action.
pub fn install_connection_actions<F>(window: &impl IsA<gio::ActionMap>, current_tab_id: F)
where
    F: Fn() -> Option<i64> + Clone + 'static,
{
    let reconnect = gio::SimpleAction::new(RECONNECT_ACTION, None);
    let current = current_tab_id.clone();
    reconnect.connect_activate(move |_, _| {
        if let ReconnectAction::NoLiveTab { .. } = activate_reconnect(current(), None, None) {
            tracing::info!("reconnect: this tab has no live transport");
        }
    });
    window.add_action(&reconnect);

    let disconnect = gio::SimpleAction::new(DISCONNECT_ACTION, None);
    disconnect.connect_activate(move |_, _| {
        if let DisconnectAction::NoLiveTab { .. } = activate_disconnect(current_tab_id()) {
            tracing::info!("disconnect: this tab has no live transport");
        }
    });
    window.add_action(&disconnect);
}

#[cfg(test)]
pub(in crate::ui) mod tests;
