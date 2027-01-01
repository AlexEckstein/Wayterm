//! Reconnect policy and driver (doc 03 §Lifecycle),
//! display-free so the whole retry loop is testable against paused time.
//! The GTK half (prompt dialog, window actions) is `ui::tabs::resilience`.
//!
//! The backoff delay applies before every attempt, the first included, so
//! attempts land at 1s, 2s, 5s, 10s, then every 60s. Every connect error is
//! retried except [`TransportError::Cancelled`] and
//! [`TransportError::HostKeyRejected`], which end the run; a policy with a
//! limit on refused sign-ins also gives up at that many
//! [`TransportError::AuthFailed`].

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::transport::types::{TransportError, TransportEvent, TransportState};

/// The backoff rungs before the cap.
pub const BACKOFF_SCHEDULE: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

/// Every attempt past the schedule waits this long.
pub const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// The refused sign-in at which a run that retries on its own gives up:
/// one a minute for as long as the tab is open could lock the account.
pub const MAX_REFUSED_SIGN_INS: u32 = 3;

/// Delay before attempt `attempt` (1-based; 0 is treated as 1).
///
/// ```
/// use std::time::Duration;
/// use wayterm::transport::reconnect::next_delay;
///
/// assert_eq!(next_delay(1), Duration::from_secs(1));
/// assert_eq!(next_delay(4), Duration::from_secs(10));
/// assert_eq!(next_delay(900), Duration::from_secs(60));
/// ```
pub fn next_delay(attempt: u32) -> Duration {
    let index = attempt.saturating_sub(1) as usize;
    BACKOFF_SCHEDULE.get(index).copied().unwrap_or(MAX_BACKOFF)
}

/// What a dropped connection does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconnectMode {
    /// Ask before every attempt (`ReconnectPolicy::default`).
    Prompt,
    /// Retry on the backoff curve without asking.
    Auto,
}

/// Retry policy for one tab. A run gives up at its `max_refusals`th refused
/// sign-in ([`TransportError::AuthFailed`]); other failures do not count,
/// and `None` retries while the tab is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub mode: ReconnectMode,
    pub max_refusals: Option<u32>,
}

impl ReconnectPolicy {
    pub const fn new(mode: ReconnectMode) -> Self {
        Self {
            mode,
            max_refusals: None,
        }
    }

    pub const fn prompt() -> Self {
        Self::new(ReconnectMode::Prompt)
    }

    pub const fn auto() -> Self {
        Self::new(ReconnectMode::Auto)
    }

    /// Auto, giving up at [`MAX_REFUSED_SIGN_INS`], when the
    /// `reconnect_on_drop` setting is on; prompt otherwise.
    pub const fn for_setting(reconnect_on_drop: bool) -> Self {
        if reconnect_on_drop {
            Self::auto().with_max_refusals(MAX_REFUSED_SIGN_INS)
        } else {
            Self::prompt()
        }
    }

    pub const fn with_max_refusals(mut self, max_refusals: u32) -> Self {
        self.max_refusals = Some(max_refusals);
        self
    }

    /// May a run go on after `refusals` refused sign-ins?
    pub fn allows_retry(&self, refusals: u32) -> bool {
        self.max_refusals.is_none_or(|max| refusals < max)
    }
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self::prompt()
    }
}

/// Progress of a [`ReconnectDriver`] run, for the UI and the tests.
#[derive(Clone, Debug, PartialEq)]
pub enum ReconnectEvent {
    BackingOff { attempt: u32, delay: Duration },
    Prompting { attempt: u32 },
    Attempting { attempt: u32 },
    AttemptFailed { attempt: u32, error: String },
    Exhausted { attempts: u32, error: String },
    Connected { attempts: u32 },
    Cancelled,
    Declined { attempt: u32 },
}

/// How a [`ReconnectDriver`] run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconnectOutcome {
    Connected { attempts: u32 },
    Cancelled,
    Declined { attempt: u32 },
    Exhausted { attempts: u32, error: String },
}

impl ReconnectOutcome {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }
}

pub type ConnectFuture = Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send>>;

/// One fresh connect through the supervisor, so tmux can reattach.
pub type ConnectFn = Arc<dyn Fn() -> ConnectFuture + Send + Sync>;

pub type ConfirmFuture = Pin<Box<dyn Future<Output = bool> + Send>>;

/// Prompt-mode responder: asks about attempt `n`, resolves to "reconnect?".
pub type ConfirmFn = Arc<dyn Fn(u32) -> ConfirmFuture + Send + Sync>;

/// Drives the reconnect state machine for one tab.
#[derive(Clone, Debug)]
pub struct ReconnectDriver {
    policy: ReconnectPolicy,
    cancel: CancellationToken,
}

impl ReconnectDriver {
    pub fn new(policy: ReconnectPolicy) -> Self {
        Self::with_cancel_token(policy, CancellationToken::new())
    }

    /// Share the tab's token, so closing the tab also stops the loop.
    pub fn with_cancel_token(policy: ReconnectPolicy, cancel: CancellationToken) -> Self {
        Self { policy, cancel }
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn policy(&self) -> &ReconnectPolicy {
        &self.policy
    }

    /// Retry until connected, cancelled, declined, or refused too often
    /// ([`ReconnectOutcome::Exhausted`]).
    ///
    /// `confirm` is only consulted in prompt mode, where a missing responder
    /// declines rather than hanging. `state_tx`, when given, receives the
    /// status-bar transitions: `Reconnecting { attempt }` before each
    /// attempt, then `Connected`, or `Disconnected` when the run gives up.
    /// One declined before its first attempt sends nothing.
    pub async fn run(
        &self,
        connect: ConnectFn,
        events: &mpsc::UnboundedSender<ReconnectEvent>,
        confirm: Option<ConfirmFn>,
        state_tx: Option<&mpsc::UnboundedSender<TransportEvent>>,
    ) -> ReconnectOutcome {
        let emit = |event| {
            let _ = events.send(event);
        };
        let set_state = |state| {
            if let Some(tx) = state_tx {
                let _ = tx.send(TransportEvent::StateChanged(state));
            }
        };
        let cancelled = || {
            tracing::info!("reconnect: cancelled");
            emit(ReconnectEvent::Cancelled);
            ReconnectOutcome::Cancelled
        };

        let mut attempt = 1;
        let mut refusals = 0;
        // Replaced by the first failure; a run shows it only if its limit
        // is zero.
        let mut last_error = String::from("no sign-in allowed");
        loop {
            if self.is_cancelled() {
                return cancelled();
            }
            if !self.policy.allows_retry(refusals) {
                let attempts = attempt - 1;
                tracing::warn!(attempts, error = %last_error, "reconnect: sign-in refused, giving up");
                emit(ReconnectEvent::Exhausted {
                    attempts,
                    error: last_error.clone(),
                });
                set_state(TransportState::Disconnected);
                return ReconnectOutcome::Exhausted {
                    attempts,
                    error: last_error,
                };
            }

            let delay = next_delay(attempt);
            tracing::info!(
                attempt,
                delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                "reconnect: backing off"
            );
            emit(ReconnectEvent::BackingOff { attempt, delay });
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => return cancelled(),
                () = tokio::time::sleep(delay) => {}
            }

            if self.policy.mode == ReconnectMode::Prompt {
                emit(ReconnectEvent::Prompting { attempt });
                let confirmed = match &confirm {
                    Some(confirm) => confirm(attempt).await,
                    None => false,
                };
                if self.is_cancelled() {
                    return cancelled();
                }
                if !confirmed {
                    tracing::info!(attempt, "reconnect: declined at the prompt");
                    emit(ReconnectEvent::Declined { attempt });
                    // Before its first attempt a run has touched nothing,
                    // and a tab asked by hand may still be connected.
                    if attempt > 1 {
                        set_state(TransportState::Disconnected);
                    }
                    return ReconnectOutcome::Declined { attempt };
                }
            }

            tracing::info!(attempt, "reconnect: attempting");
            emit(ReconnectEvent::Attempting { attempt });
            set_state(TransportState::Reconnecting { attempt });
            match connect().await {
                Ok(()) => {
                    tracing::info!(attempts = attempt, "reconnect: connected");
                    emit(ReconnectEvent::Connected { attempts: attempt });
                    set_state(TransportState::Connected);
                    return ReconnectOutcome::Connected { attempts: attempt };
                }
                Err(TransportError::Cancelled) => {
                    set_state(TransportState::Disconnected);
                    return cancelled();
                }
                // A declined prompt: trying again would only raise the
                // same warning (doc 03 §Reconnect).
                Err(err @ TransportError::HostKeyRejected(_)) => {
                    tracing::warn!(attempt, error = %err, "reconnect: host key rejected");
                    emit(ReconnectEvent::Declined { attempt });
                    set_state(TransportState::Disconnected);
                    return ReconnectOutcome::Declined { attempt };
                }
                Err(err) => {
                    if matches!(err, TransportError::AuthFailed(_)) {
                        refusals += 1;
                    }
                    last_error = err.to_string();
                    tracing::warn!(attempt, error = %last_error, "reconnect: attempt failed");
                    emit(ReconnectEvent::AttemptFailed {
                        attempt,
                        error: last_error.clone(),
                    });
                }
            }
            attempt = attempt.saturating_add(1);
        }
    }

    /// [`run`](Self::run) on a tokio task.
    pub fn spawn(
        self,
        connect: ConnectFn,
        events: mpsc::UnboundedSender<ReconnectEvent>,
        confirm: Option<ConfirmFn>,
        state_tx: Option<mpsc::UnboundedSender<TransportEvent>>,
    ) -> tokio::task::JoinHandle<ReconnectOutcome> {
        tokio::spawn(async move { self.run(connect, &events, confirm, state_tx.as_ref()).await })
    }
}

/// Could a process still be running on the other end?
pub fn is_live(state: &TransportState) -> bool {
    !matches!(
        state,
        TransportState::Disconnected | TransportState::Error(_)
    )
}

/// Ask before closing a tab whose transport is live (setting `confirm_close`).
pub fn should_confirm_close(state: &TransportState, confirm_close_setting: bool) -> bool {
    confirm_close_setting && is_live(state)
}
