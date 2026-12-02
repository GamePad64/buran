//! Transport bridge: assemble a connectome stream into one framed socket.
//!
//! `SessionHandle::open_stream()` yields an opaque `(impl AsyncWrite, impl
//! AsyncRead)` pair — the QUIC halves of one bidirectional stream. The hub
//! dialect (see `buran_hub_client::framing`) speaks over a single
//! bidirectional object, so [`BridgeStream`] re-joins the halves by pure
//! delegation. It is generic over `(W, R)` rather than tied to connectome
//! types: unit tests drive it with tokio duplex halves, and real
//! `open_stream()` call sites fit the same constructor. It never wraps
//! concrete connectome types because the halves are `impl Trait` — the
//! generic is the only seam.

use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// One bidirectional byte stream assembled from a writer half and a reader
/// half (a connectome `open_stream()` pair, a unix socket split, or a test
/// duplex). Implements `AsyncRead`/`AsyncWrite` by delegating each poll to
/// the corresponding half; readiness semantics are the halves' own.
pub struct BridgeStream<W, R> {
    writer: W,
    reader: R,
}

impl<W, R> BridgeStream<W, R> {
    /// Join a writer half and a reader half. `SessionHandle::open_stream()`
    /// already returns `(writer, reader)`; `tokio::io::split` returns the
    /// opposite order, so pass those halves swapped.
    pub fn new(writer: W, reader: R) -> Self {
        Self { writer, reader }
    }
}

impl<W: AsyncWrite + Unpin, R: AsyncRead + Unpin> AsyncWrite for BridgeStream<W, R> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

impl<W: AsyncWrite + Unpin, R: AsyncRead + Unpin> AsyncRead for BridgeStream<W, R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.reader).poll_read(cx, buf)
    }
}

impl<W, R> Unpin for BridgeStream<W, R>
where
    W: Unpin,
    R: Unpin,
{
}

/// Helper for connectome call sites: turn a `SessionHandle::open_stream()`
/// writer+reader pair into a bridge. Written as a free function over the
/// opaque halves so no connectome type appears in this crate's public API.
pub fn bridge_stream<W, R>(writer: W, reader: R) -> BridgeStream<W, R> {
    BridgeStream::new(writer, reader)
}
