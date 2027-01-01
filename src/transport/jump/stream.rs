//! The jump channel as the byte stream of the target's session.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The most a write that has to wait reads ahead. The session sends no window
/// adjustments meanwhile, so a target can send no more than its open
/// channels' windows still allow, which is far less than this.
const READ_AHEAD: usize = 32 * 1024 * 1024;

/// A channel stream whose writes fail once the other end is done.
///
/// russh's own does not: a write that has used up the window waits for more,
/// which a closed channel never gets, and nothing else runs on the session
/// over it meanwhile, its keepalives included. So a write that has to wait
/// reads on until it can go or the channel has ended, and keeps what it read
/// for the reader. Reads and writes are expected from one task, as a russh
/// session makes them: what is read ahead wakes no reader.
pub(super) struct FailOnClose<S> {
    channel: S,
    ahead: VecDeque<u8>,
    ended: bool,
}

impl<S> FailOnClose<S> {
    pub(super) fn new(channel: S) -> Self {
        Self {
            channel,
            ahead: VecDeque::new(),
            ended: false,
        }
    }
}

impl<S: AsyncRead + Unpin> FailOnClose<S> {
    /// Keep what has arrived, noting the end.
    fn read_ahead(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        let mut chunk = [0; 16 * 1024];
        while !self.ended && self.ahead.len() < READ_AHEAD {
            let mut read = ReadBuf::new(&mut chunk);
            match Pin::new(&mut self.channel).poll_read(cx, &mut read) {
                Poll::Ready(Ok(())) if read.filled().is_empty() => self.ended = true,
                Poll::Ready(Ok(())) => self.ahead.extend(read.filled()),
                Poll::Ready(Err(err)) => return Err(err),
                Poll::Pending => break,
            }
        }
        Ok(())
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for FailOnClose<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.ahead.is_empty() {
            let (front, _) = self.ahead.as_slices();
            let taken = front.len().min(buf.remaining());
            buf.put_slice(&front[..taken]);
            self.ahead.drain(..taken);
            return Poll::Ready(Ok(()));
        }
        if self.ended {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.channel).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for FailOnClose<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Poll::Ready(written) = Pin::new(&mut self.channel).poll_write(cx, data) {
            return Poll::Ready(written);
        }
        self.read_ahead(cx)?;
        if self.ended {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        Poll::Pending
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.channel).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.channel).poll_shutdown(cx)
    }
}
