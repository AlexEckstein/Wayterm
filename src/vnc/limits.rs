//! The size limits built into vnc-rs 0.6.0, which neither exposes nor lets
//! them be set, and what Wayterm says when a server goes over one (doc 08
//! §Limitations).

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const MAX_SIDE: u16 = 8192;
const MAX_PIXELS: u32 = 8_294_400;

/// The first four bytes read since the last write on a [`Tap`]. The crate
/// writes ClientInit, then reads the desktop's width and height and refuses
/// them on the spot (RFC 6143 §7.3.2), so after a refused handshake they are
/// what is left here.
#[derive(Clone, Default)]
pub(super) struct Reply(Arc<Mutex<Vec<u8>>>);

impl Reply {
    fn bytes(&self) -> MutexGuard<'_, Vec<u8>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// What to say of a handshake that ended in `error`, if the desktop's
    /// size is what ended it.
    pub(super) fn oversized_desktop(&self, error: &::vnc::VncError) -> Option<String> {
        if !matches!(error, ::vnc::VncError::InvalidImageData) {
            return None;
        }
        let [w0, w1, h0, h1] = self.bytes()[..] else {
            return None;
        };
        let width = u16::from_be_bytes([w0, w1]);
        let height = u16::from_be_bytes([h0, h1]);
        let over = width > MAX_SIDE
            || height > MAX_SIDE
            || u32::from(width) * u32::from(height) > MAX_PIXELS;
        over.then(|| {
            format!(
                "the server's desktop is {width}x{height}, over the VNC library's limit of \
                 {MAX_SIDE} pixels a side and {MAX_PIXELS} in all"
            )
        })
    }
}

/// The reason shown for a session the crate ended with `reason`: its own
/// words for a server over one of its limits do not name the limit.
pub(super) fn explain(reason: String) -> String {
    use ::vnc::VncError as E;
    if reason == E::InvalidImageData.to_string() {
        // Also what the crate says of damaged data.
        format!(
            "the VNC library refused the server's data: a desktop over {MAX_SIDE} pixels a \
             side or {MAX_PIXELS} in all, or a damaged update"
        )
    } else if reason == E::General("VNC string exceeds size limit".into()).to_string() {
        "the server's clipboard text is over the VNC library's 1 MiB limit".into()
    } else {
        reason
    }
}

/// A stream that keeps its [`Reply`] up to date.
pub(super) struct Tap<S> {
    stream: S,
    reply: Reply,
}

impl<S> Tap<S> {
    pub(super) fn new(stream: S, reply: Reply) -> Self {
        Self { stream, reply }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Tap<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.stream).poll_read(cx, buf);
        let mut bytes = self.reply.bytes();
        let room = 4 - bytes.len();
        bytes.extend(buf.filled()[before..].iter().take(room));
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Tap<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.reply.bytes().clear();
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
