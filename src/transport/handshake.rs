//! The time limit on one hop's dial: reaching the server and exchanging keys
//! with it (doc 04 §Connect timeout).

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use russh::client::{self, Config, Handle};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::transport::connection::{AppClientHandler, HandlerError};
use crate::transport::supervisor::ConnectParams;
use crate::transport::types::TransportError;

/// What the server gets, per hop, to accept the connection and finish the
/// key exchange. An old device may need many seconds for a large key
/// exchange group.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
#[error("timed out after {} s waiting for {host}:{port}", limit.as_secs())]
pub struct HandshakeTimeout {
    host: String,
    port: u16,
    limit: Duration,
}

impl From<HandshakeTimeout> for TransportError {
    fn from(err: HandshakeTimeout) -> Self {
        Self::ConnectionFailed(err.to_string())
    }
}

/// One hop's dial, from its first step until keys are exchanged, against
/// [`HANDSHAKE_TIMEOUT`].
pub(crate) struct Handshake<'a> {
    params: &'a ConnectParams,
    clock: Arc<ServerClock>,
}

impl<'a> Handshake<'a> {
    /// The clock runs from here.
    pub(crate) fn start(params: &'a ConnectParams) -> Self {
        Self {
            params,
            clock: Arc::default(),
        }
    }

    /// Run one step of the dial in what is left of the limit.
    pub(crate) async fn within<T>(
        &self,
        step: impl Future<Output = T>,
    ) -> Result<T, HandshakeTimeout> {
        tokio::select! {
            biased;
            done = step => Ok(done),
            () = self.clock.reaches(HANDSHAKE_TIMEOUT) => Err(HandshakeTimeout {
                host: self.params.host.clone(),
                port: self.params.port,
                limit: HANDSHAKE_TIMEOUT,
            }),
        }
    }

    /// Exchange SSH keys over `stream` in what is left of the limit, not
    /// counting `handler`'s host-key check. `stream` is closed if this fails
    /// or is dropped.
    pub(crate) async fn connect<S>(
        &self,
        config: Arc<Config>,
        stream: S,
        handler: AppClientHandler,
    ) -> Result<Handle<AppClientHandler>, HandlerError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let cut = CancellationToken::new();
        let stream = CutStream {
            inner: stream,
            cut: Box::pin(cut.clone().cancelled_owned()),
        };
        let cut_on_drop = cut.drop_guard();
        let handler = handler.with_clock(Arc::clone(&self.clock));
        let handle = self
            .within(client::connect_stream(config, stream, handler))
            .await??;
        cut_on_drop.disarm();
        Ok(handle)
    }
}

/// How long a dial has waited on the server: the time since the clock was
/// made, less what [`Self::paused`] took.
pub(crate) struct ServerClock {
    started: Instant,
    pauses: Mutex<Pauses>,
    resumed: Notify,
}

#[derive(Default)]
struct Pauses {
    total: Duration,
    since: Option<Instant>,
}

impl Default for ServerClock {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            pauses: Mutex::default(),
            resumed: Notify::new(),
        }
    }
}

impl ServerClock {
    /// Stop the clock until the guard drops, for a wait on the user.
    pub(crate) fn pause(&self) -> Paused<'_> {
        self.pauses().since = Some(Instant::now());
        Paused(self)
    }

    /// `None` while the clock is stopped.
    fn waited(&self) -> Option<Duration> {
        let pauses = self.pauses();
        match pauses.since {
            Some(_) => None,
            None => Some(self.started.elapsed().saturating_sub(pauses.total)),
        }
    }

    /// Until the server has been waited on for `limit`.
    async fn reaches(&self, limit: Duration) {
        loop {
            match self.waited() {
                None => self.resumed.notified().await,
                Some(waited) if waited >= limit => return,
                Some(waited) => tokio::time::sleep(limit - waited).await,
            }
        }
    }

    fn pauses(&self) -> MutexGuard<'_, Pauses> {
        self.pauses.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Keeps a [`ServerClock`] stopped while it lives.
pub(crate) struct Paused<'a>(&'a ServerClock);

impl Drop for Paused<'_> {
    fn drop(&mut self) {
        {
            let mut pauses = self.0.pauses();
            if let Some(since) = pauses.since.take() {
                pauses.total += since.elapsed();
            }
        }
        self.0.resumed.notify_one();
    }
}

/// A stream that fails once `cut` fires. russh exchanges keys in a task of
/// its own, which outlives a dropped `connect_stream` for as long as the
/// server stays silent; the failure is what ends it.
struct CutStream<S> {
    inner: S,
    cut: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl<S> CutStream<S> {
    fn check(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        match self.cut.as_mut().poll(cx) {
            Poll::Ready(()) => Err(io::ErrorKind::ConnectionAborted.into()),
            Poll::Pending => Ok(()),
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for CutStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for CutStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check(cx)?;
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.check(cx)?;
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

#[cfg(test)]
mod tests;
