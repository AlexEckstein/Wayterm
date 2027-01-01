use std::sync::Arc;

use async_trait::async_trait;
use russh::{Channel, ChannelMsg, ChannelWriteHalf, Pty, client::Msg};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::store::model::TMUX_NAME_PREFIX;
use crate::transport::connection::SshConnection;
use crate::transport::types::{
    SharedState, Transport, TransportError, TransportEvent, TransportState, TransportType,
};

/// Shown in the terminal when the server refuses it a PTY (a `no-pty` key,
/// say).
const PTY_REFUSED: &str = "\r\n\x1b[0m\x1b[1mThe server refused a terminal (PTY) for this session.\x1b[0m \
                           There is no prompt or line editing.\r\n";

/// Why a tab ends when the server refuses to start its shell, or tmux.
const SHELL_REFUSED: &str = "The server refused to start a shell for this session.";
const TMUX_REFUSED: &str = "The server refused to start tmux for this session.";

/// SSH byte-stream transport: one PTY channel on a shared, supervisor-owned
/// [`SshConnection`] (doc 04). Disconnecting closes only this channel.
pub struct SSHTransport {
    connection: Arc<SshConnection>,
    channel_write: Option<ChannelWriteHalf<Msg>>,
    reader_task: Option<JoinHandle<()>>,
    event_tx: mpsc::Sender<TransportEvent>,
    cancel_token: CancellationToken,
    /// The terminal's measured grid at connect time.
    initial_rows: u32,
    initial_cols: u32,
    state: SharedState,
    /// The tmux session's bare name while persistence is on (doc 04).
    tmux_session: Option<String>,
}

impl SSHTransport {
    pub fn new(
        connection: Arc<SshConnection>,
        event_tx: mpsc::Sender<TransportEvent>,
        initial_rows: u32,
        initial_cols: u32,
    ) -> Self {
        Self {
            connection,
            channel_write: None,
            reader_task: None,
            state: SharedState::new(event_tx.clone()),
            event_tx,
            cancel_token: CancellationToken::new(),
            initial_rows,
            initial_cols,
            tmux_session: None,
        }
    }

    /// A session channel with its PTY, running the shell (or tmux). Both
    /// requests ask for a reply, which the reader gets: waiting for one here
    /// would hang on a server that never sends it.
    async fn open_terminal(&self) -> Result<Channel<Msg>, TransportError> {
        // Held until both are on their way, so that a connect given up first
        // leaves no channel open on the server.
        let mut opened = self.connection.open_unclaimed_session().await?;
        let channel = opened.channel()?;
        channel
            .request_pty(
                true,
                "xterm-256color",
                self.initial_cols,
                self.initial_rows,
                0,
                0,
                // The terminal sends UTF-8: without this a Backspace in
                // canonical mode erases one byte of a character (RFC 8160).
                &[(Pty::IUTF8, 1)],
            )
            .await
            .map_err(TransportError::from_russh)?;
        let started = match &self.tmux_session {
            Some(suffix) => {
                // `-A` attaches to the session if it already exists.
                let name = format!("{TMUX_NAME_PREFIX}{suffix}");
                let command = format!("tmux new -A -s {}", shell_quote(&name));
                channel.exec(true, command.as_bytes()).await
            }
            None => channel.request_shell(true).await,
        };
        started.map_err(TransportError::from_russh)?;
        opened.claim()
    }
}

/// Quote one argument for the remote `/bin/sh -c` (tmux session names may
/// contain `;` and other metacharacters).
pub(crate) fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_alphanumeric() || "_-./@+".contains(c))
    {
        return s.into();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[async_trait]
impl Transport for SSHTransport {
    async fn connect(&mut self) -> Result<(), TransportError> {
        if self.state.get() == TransportState::Connected {
            return Err(TransportError::ChannelError("already connected".into()));
        }
        self.state.set(TransportState::Connecting);
        let channel = match self.open_terminal().await {
            Ok(channel) => channel,
            Err(err) => {
                self.state.set(TransportState::Disconnected);
                return Err(err);
            }
        };

        // The reader task owns the read half: the only path bytes take in.
        let (mut read_half, write_half) = channel.split();
        self.channel_write = Some(write_half);
        // Connected before the reader starts, so an end it reports at once
        // is never overwritten.
        self.state.set(TransportState::Connected);
        let (event_tx, state) = (self.event_tx.clone(), self.state.clone());
        let refused = match self.tmux_session {
            Some(_) => TMUX_REFUSED,
            None => SHELL_REFUSED,
        };
        // A fresh token per connect: a reconnect must not inherit a cancel.
        self.cancel_token = CancellationToken::new();
        let cancel = self.cancel_token.clone();
        self.reader_task = Some(tokio::spawn(async move {
            // An exit status (or signal) means the remote process ended, so
            // the close that follows is the session ending, not a drop.
            let mut exited = false;
            // Replies come in the order of the requests: the PTY's first,
            // then the shell's or tmux's.
            let mut pty_answered = false;
            loop {
                let msg = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    msg = read_half.wait() => msg,
                };
                match msg {
                    // stderr is shown inline with stdout.
                    Some(ChannelMsg::Data { data })
                    | Some(ChannelMsg::ExtendedData { data, .. }) => {
                        let event = TransportEvent::DataReceived(data.to_vec());
                        if event_tx.send(event).await.is_err() {
                            break; // tab closed
                        }
                    }
                    Some(ChannelMsg::ExitStatus { .. }) | Some(ChannelMsg::ExitSignal { .. }) => {
                        exited = true;
                    }
                    Some(ChannelMsg::Success) => pty_answered = true,
                    // The session goes on without a PTY, as OpenSSH's does.
                    Some(ChannelMsg::Failure) if !pty_answered => {
                        pty_answered = true;
                        let notice = TransportEvent::DataReceived(PTY_REFUSED.into());
                        if event_tx.send(notice).await.is_err() {
                            break; // tab closed
                        }
                    }
                    // Without a shell there is no session. This is no lost
                    // connection: a redial would be refused again.
                    Some(ChannelMsg::Failure) => {
                        state.set(TransportState::Disconnected);
                        let _ = event_tx.send(TransportEvent::Error(refused.into())).await;
                        break;
                    }
                    // OpenSSH sends EOF *before* the exit status, so EOF
                    // alone ends nothing: wait for the close.
                    Some(ChannelMsg::Close) | None => {
                        // Recorded before it is reported, so `state()`
                        // agrees with the event.
                        state.set(TransportState::Disconnected);
                        let event = if exited {
                            TransportEvent::SessionEnded
                        } else {
                            TransportEvent::ConnectionLost
                        };
                        let _ = event_tx.send(event).await;
                        break;
                    }
                    Some(_) => {}
                }
            }
        }));
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), TransportError> {
        self.cancel_token.cancel();
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
        // A split half sends nothing when dropped, so the close is explicit.
        // Only this channel closes: the shared connection stays up for its
        // other consumers. An error means the channel or the connection is
        // already gone.
        if let Some(channel) = self.channel_write.take() {
            let _ = channel.close().await;
        }
        self.state.set(TransportState::Disconnected);
        Ok(())
    }

    fn state(&self) -> TransportState {
        self.state.get()
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), TransportError> {
        let channel = self
            .channel_write
            .as_mut()
            .ok_or(TransportError::Disconnected)?;
        channel
            .data_bytes(data.to_vec())
            .await
            .map_err(TransportError::from_russh)
    }

    async fn resize(&mut self, rows: u32, cols: u32) -> Result<(), TransportError> {
        let channel = self
            .channel_write
            .as_mut()
            .ok_or(TransportError::Disconnected)?;
        channel
            .window_change(cols, rows, 0, 0)
            .await
            .map_err(TransportError::from_russh)
    }

    fn set_tmux_enabled(&mut self, enabled: bool, session_name: String) {
        self.tmux_session = enabled.then_some(session_name);
    }

    fn transport_type(&self) -> TransportType {
        TransportType::SSH
    }

    fn description(&self) -> String {
        let c = &self.connection;
        format!("{}@{}:{}", c.username(), c.host(), c.port())
    }
}

/// A transport dropped without [`Transport::disconnect`] (a pump aborted
/// after its close timeout) still closes its channel, or the remote shell
/// would outlive the tab for as long as the connection stays up.
impl Drop for SSHTransport {
    fn drop(&mut self) {
        self.cancel_token.cancel();
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
        if let Some(channel) = self.channel_write.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                let _ = channel.close().await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::shell_quote;

    #[test]
    fn shell_quote_escapes_metacharacters() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("wayterm-prod_1"), "wayterm-prod_1");
        assert_eq!(shell_quote("a;b"), "'a;b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }
}
