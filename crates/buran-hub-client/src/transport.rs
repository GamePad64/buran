//! Unix-socket transport for hub clients (TUI, WebUI bridge), plus a generic
//! `connect_over` for any already-split byte stream (the connectome bridge).
//!
//! `HubConnection` pairs a framed JSON writer with a reader pump: `send`
//! writes a request and waits for the matching response id; `next_update`
//! surfaces notifications (`session/update`-shaped) tagged with their
//! session id. Tests use in-memory duplex streams; real sockets arrive with
//! the hub server (Task 3/4).
//!
//! Update delivery ruling (Task 12): a notification that arrives while a
//! request is in flight must NOT be dropped — a TUI awaiting a prompt
//! response would silently lose transcript chunks. `send` therefore stashes
//! such updates into a pending queue that `next_update` drains first, and
//! `updates()` hands out a broadcast receiver so a dedicated pump task can
//! consume updates concurrently with request sends (single reader per
//! receiver; lagging receivers skip, they never stall the pump).

use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use crate::framing;
use crate::protocol::HubRequest;

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("failed to connect to hub socket at {path}: {source}")]
    Connect {
        path: String,
        source: std::io::Error,
    },
    #[error("hub closed the connection during dialect handshake")]
    Handshake,
}

/// A `session/update`-shaped notification tagged with its session id.
#[derive(Debug, Clone)]
pub struct HubUpdate {
    pub session_id: String,
    pub payload: serde_json::Value,
}

enum Event {
    Response(serde_json::Value),
    Update(HubUpdate),
}

/// Minimal framed-JSON connection to the hub.
pub struct HubConnection<W: AsyncWriteExt + Unpin + Send> {
    writer: WriteHalf<W>,
    next_id: i64,
    events: mpsc::Receiver<Event>,
    /// Updates that arrived while a request was in flight (`send` skipped
    /// them); drained by `next_update` before blocking on the channel.
    pending_updates: std::collections::VecDeque<HubUpdate>,
    /// Broadcast fan-out of every update (see the module ruling); None
    /// until the first `updates()` call, so connections that never ask pay
    /// nothing.
    update_tx: Option<tokio::sync::broadcast::Sender<HubUpdate>>,
}

/// Connection over a real unix socket (production).
pub type SocketConnection = HubConnection<UnixStream>;

impl<W: AsyncWriteExt + Unpin + Send> HubConnection<W> {
    /// Send a request and await the correlated JSON-RPC response result.
    /// Send a raw `_buran/*` dialect request (a method the typed
    /// [`HubRequest`] enum does not carry — the buran-specific extensions
    /// stay out of the typed protocol until a second client needs them).
    pub async fn send_raw(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        let id = self.next_id;
        self.next_id += 1;
        let envelope = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let payload = serde_json::to_vec(&envelope)?;
        framing::write_frame(&mut self.writer, &payload).await?;
        self.writer.flush().await?;
        loop {
            match self.events.recv().await {
                Some(Event::Response(v)) => {
                    if v.get("id") == Some(&serde_json::json!(id)) {
                        if let Some(err) = v.get("error") {
                            anyhow::bail!("hub request failed: {err}");
                        }
                        return Ok(v.get("result").cloned().unwrap_or(serde_json::Value::Null));
                    }
                }
                Some(Event::Update(u)) => {
                    if let Some(tx) = &self.update_tx {
                        let _ = tx.send(u.clone());
                    }
                    self.pending_updates.push_back(u);
                    continue;
                }
                None => anyhow::bail!("hub connection closed"),
            }
        }
    }

    pub async fn send(&mut self, req: HubRequest) -> anyhow::Result<serde_json::Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut envelope = serde_json::to_value(&req)?;
        envelope["jsonrpc"] = serde_json::json!("2.0");
        envelope["id"] = serde_json::json!(id);
        let payload = serde_json::to_vec(&envelope)?;
        framing::write_frame(&mut self.writer, &payload).await?;
        // QUIC send streams buffer until flush; a unix socket flush is a
        // no-op past the kernel buffer, so this is free on every transport
        // (the missing flush left the first request on a connectome
        // connection stuck in the send-stream buffer).
        self.writer.flush().await?;
        loop {
            match self.events.recv().await {
                Some(Event::Response(v)) => {
                    if v.get("id") == Some(&serde_json::json!(id)) {
                        if let Some(err) = v.get("error") {
                            anyhow::bail!("hub request failed: {err}");
                        }
                        return Ok(v.get("result").cloned().unwrap_or(serde_json::Value::Null));
                    }
                    // A response for an earlier, already-abandoned request;
                    // v1 has only one in-flight request, so this is not reachable.
                }
                Some(Event::Update(u)) => {
                    // Never dropped: stashed for `next_update` AND fanned
                    // out to broadcast subscribers (a UI pump running
                    // alongside request sends).
                    if let Some(tx) = &self.update_tx {
                        let _ = tx.send(u.clone());
                    }
                    self.pending_updates.push_back(u);
                    continue;
                }
                None => anyhow::bail!("hub connection closed"),
            }
        }
    }

    /// A broadcast receiver for session updates, so a dedicated pump task
    /// can consume updates while the connection handle stays free for
    /// request sends. Lagging receivers skip missed updates (broadcast
    /// semantics) — a transcript UI must drain promptly. Only one pump per
    /// connection: `next_update` remains the sequential alternative.
    ///
    /// Call this BEFORE traffic starts flowing: updates that arrived while
    /// a request was in flight BEFORE the first `updates()` call went only
    /// to the pending queue (`next_update`) — the broadcast sender is
    /// created lazily here, so those earlier updates are NOT retro-fanned
    /// out. In practice the pump subscribes right after connect.
    pub fn updates(&mut self) -> tokio::sync::broadcast::Receiver<HubUpdate> {
        match &self.update_tx {
            Some(tx) => tx.subscribe(),
            None => {
                let (tx, rx) = tokio::sync::broadcast::channel(256);
                self.update_tx = Some(tx);
                rx
            }
        }
    }

    /// Read the next notification update, or `None` when the hub
    /// disconnects. Pending updates stashed during a `send` drain first.
    pub async fn next_update(&mut self) -> Option<HubUpdate> {
        if let Some(u) = self.pending_updates.pop_front() {
            return Some(u);
        }
        loop {
            match self.events.recv().await {
                Some(Event::Update(u)) => {
                    if let Some(tx) = &self.update_tx {
                        let _ = tx.send(u.clone());
                    }
                    return Some(u);
                }
                Some(Event::Response(_)) => continue,
                None => return None,
            }
        }
    }

    /// Close the connection.
    pub fn close(self) {}
}

impl SocketConnection {
    /// Connect over a unix socket, performing the `b'J'` dialect handshake.
    ///
    /// Routes through [`HubConnection::connect_over`] so the dialect exchange
    /// cannot drift from the connectome path. Splitting before the handshake
    /// is byte-identical to handshaking on the unsplit stream: the client
    /// writes `b'J'` first, and nothing is in flight to miss.
    pub async fn connect_unix(path: &Path) -> Result<SocketConnection, ConnectError> {
        let stream = UnixStream::connect(path)
            .await
            .map_err(|source| ConnectError::Connect {
                path: path.display().to_string(),
                source,
            })?;
        let (reader, writer) = tokio::io::split(stream);
        Self::connect_over(reader, writer).await
    }

    /// Connect over a unix socket and box the connection behind the
    /// locator's generic write half. The UNsplit socket is boxed and
    /// split once — re-typing an already-built [`HubConnection`] would
    /// mean pulling the reader back out of the pump task, which the
    /// channel does not allow. Boxing the raw stream before the
    /// handshake keeps both paths on [`HubConnection::connect_over`],
    /// so the dialect exchange never forks.
    pub async fn connect_unix_boxed(
        path: &Path,
    ) -> Result<crate::locator::LocatedConnection, ConnectError> {
        let stream = UnixStream::connect(path)
            .await
            .map_err(|source| ConnectError::Connect {
                path: path.display().to_string(),
                source,
            })?;
        let boxed: Box<dyn crate::locator::Duplex> = Box::new(stream);
        let (reader, writer) = tokio::io::split(boxed);
        HubConnection::connect_over(reader, writer).await
    }
}

impl<W: AsyncWriteExt + Unpin + Send> HubConnection<W> {
    /// Generic constructor for any transport whose halves are already split:
    /// `tokio::io::split` of a unix socket, or of a test duplex. Performs the
    /// `b'J'` dialect handshake and starts the reader pump.
    ///
    /// The type parameter stays the *unsplit* stream (`UnixStream` for
    /// [`SocketConnection`], which stores `WriteHalf<W>`). Callers that hold
    /// one joined `AsyncRead + AsyncWrite` split it first;
    /// [`SocketConnection::connect_unix`] and [`SocketConnection::connect_unix_boxed`]
    /// do the same. The reader is `Send + 'static` because the pump is a
    /// spawned task — the returned future is `Send` when `W` is.
    pub async fn connect_over<R>(
        mut reader: ReadHalf<R>,
        mut writer: WriteHalf<W>,
    ) -> Result<Self, ConnectError>
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        writer
            .write_all(&[framing::DIALECT_BYTE])
            .await
            .map_err(|_| ConnectError::Handshake)?;
        let mut answer = [0u8; 1];
        // Moved into the pump only after the byte matches, so a failed
        // handshake leaves no reader task.
        reader
            .read_exact(&mut answer)
            .await
            .map_err(|_| ConnectError::Handshake)?;
        if answer[0] != framing::DIALECT_BYTE {
            return Err(ConnectError::Handshake);
        }
        Ok(HubConnection {
            writer,
            next_id: 1,
            events: spawn_pump(reader),
            pending_updates: std::collections::VecDeque::new(),
            update_tx: None,
        })
    }

    /// Assemble a connection from an UNsplit duplex whose first-contact
    /// work is already done: the connectome dial path writes the proof
    /// frame AND the `b'J'` byte on the raw writer BEFORE calling this —
    /// the hub answers `b'J'` while the halves are still joined, the
    /// answer is consumed (and checked, not trusted) here, and only then
    /// is the stream split and the pump started. `connect_over` cannot
    /// serve this caller: it would write a second proof-time dialect byte
    /// the hub-side byte-ambiguity window would misread as a frame prefix.
    pub async fn connect_after_handshake<S>(mut stream: S) -> Result<HubConnection<S>, ConnectError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut answer = [0u8; 1];
        stream
            .read_exact(&mut answer)
            .await
            .map_err(|_| ConnectError::Handshake)?;
        if answer[0] != framing::DIALECT_BYTE {
            return Err(ConnectError::Handshake);
        }
        let (reader, writer) = tokio::io::split(stream);
        Ok(HubConnection {
            // The first-contact `initialize` spent id 1 on the wire; the
            // hub's reply to it is already in flight and must never be
            // mistaken for the caller's first request response.
            next_id: 2,
            writer,
            events: spawn_pump(reader),
            pending_updates: std::collections::VecDeque::new(),
            update_tx: None,
        })
    }
}

impl HubConnection<tokio::io::DuplexStream> {
    /// In-memory pair for tests: `((connection, pump handle), mock hub)`.
    pub fn pair() -> (
        (HubConnection<tokio::io::DuplexStream>, PumpHandle),
        MockHub,
    ) {
        let (client_side, hub_side) = tokio::io::duplex(64);
        let (_cr, cw) = tokio::io::split(client_side);
        let (hr, hw) = tokio::io::split(hub_side);
        let conn = HubConnection {
            writer: cw,
            next_id: 1,
            events: spawn_pump(_cr),
            pending_updates: std::collections::VecDeque::new(),
            update_tx: None,
        };
        (
            (conn, PumpHandle::default()),
            MockHub {
                reader: hr,
                writer: hw,
            },
        )
    }
}
fn spawn_pump<R>(mut reader: ReadHalf<R>) -> mpsc::Receiver<Event>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        while let Ok(frame) = framing::read_frame(&mut reader).await {
            let v: serde_json::Value =
                serde_json::from_slice(&frame).unwrap_or(serde_json::Value::Null);
            // Env-gated wire trace (BURAN_HUB_CLIENT_DEBUG=1): stderr only, so it
            // never reaches the transcript or the ACP channel.
            if std::env::var_os("BURAN_HUB_CLIENT_DEBUG").is_some() {
                let s = serde_json::to_string(&v).unwrap_or_default();
                eprintln!("buran-tui wire: {}", &s[..s.len().min(160)]);
            }
            let event = if v.get("method").is_some() {
                let session_id = v["params"]["sessionId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                Event::Update(HubUpdate {
                    session_id,
                    payload: v,
                })
            } else {
                Event::Response(v)
            };
            if tx.send(event).await.is_err() {
                break;
            }
        }
    });
    rx
}

/// Keeps the connection's reader pump alive; dropping the connection's
/// receiver ends it naturally, this type only names the other half in `pair`.
#[derive(Default)]
pub struct PumpHandle {
    _private: (),
}

/// Mock hub endpoint for in-memory tests: read requests, write frames.
pub struct MockHub {
    reader: ReadHalf<tokio::io::DuplexStream>,
    writer: WriteHalf<tokio::io::DuplexStream>,
}

impl MockHub {
    pub async fn read_frame(&mut self) -> anyhow::Result<Vec<u8>> {
        Ok(framing::read_frame(&mut self.reader).await?)
    }

    pub async fn write_frame(&mut self, payload: &[u8]) -> anyhow::Result<()> {
        Ok(framing::write_frame(&mut self.writer, payload).await?)
    }
}

/// A raw framed socket to the hub with BOTH directions exposed, for
/// proxies that forward foreign JSON-RPC (the `attach` stdio bridge):
/// unlike [`HubConnection`] it does not own a request id counter and does
/// not route — it reads any frame and writes any frame. The dialect
/// handshake is performed at construction (`connect_unix`) or by the caller
/// (`from_io`, the hub accept path).
///
/// Default type parameters are the unix halves, so `RawSocket` with no
/// arguments stays the type `attach` already names. A separate alias would
/// be a second name for the same type; the hub accept path (connectome)
/// spells `RawSocket::from_io(reader, writer)` and gets a different `R`/`W`
/// without touching the unix call sites.
pub struct RawSocket<R = ReadHalf<UnixStream>, W = WriteHalf<UnixStream>> {
    reader: R,
    writer: W,
}

impl<W: AsyncWrite + Unpin, R: AsyncRead + Unpin> RawSocket<R, W> {
    /// Assemble a raw socket from already-split halves. The dialect handshake
    /// must already be done — unlike [`RawSocket::connect_unix`] this is the
    /// raw assembler the hub accept path uses over a connectome stream.
    ///
    /// Argument order is `(reader, writer)`, matching `tokio::io::split`.
    /// `SessionHandle::open_stream()` yields `(writer, reader)`, so pass that
    /// pair swapped — or split the connectome `BridgeStream` and forward the
    /// halves in split order.
    pub fn from_io(reader: R, writer: W) -> RawSocket<R, W> {
        RawSocket { reader, writer }
    }

    /// Split into independently owned halves: the reader goes to one task
    /// (hub→client pump), the writer to another (client→hub pump). The
    /// dialect handshake must already be done. On the default unix type this
    /// is the same `(ReadHalf<UnixStream>, WriteHalf<UnixStream>)` `attach`
    /// already destructures.
    pub fn into_parts(self) -> (R, W) {
        (self.reader, self.writer)
    }
}

impl<W: AsyncWrite + Unpin, R: AsyncRead + Unpin> AsyncWrite for RawSocket<R, W> {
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

impl<W: AsyncWrite + Unpin, R: AsyncRead + Unpin> AsyncRead for RawSocket<R, W> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.reader).poll_read(cx, buf)
    }
}

impl<R, W> Unpin for RawSocket<R, W>
where
    R: Unpin,
    W: Unpin,
{
}

impl<W: AsyncWrite + Unpin, R: AsyncRead + Unpin> RawSocket<R, W> {
    /// Read one raw frame payload; `Err` on EOF or a corrupt frame.
    pub async fn read_frame(&mut self) -> anyhow::Result<Vec<u8>> {
        Ok(framing::read_frame(&mut self.reader).await?)
    }

    /// Write one raw frame payload.
    pub async fn write_frame(&mut self, payload: &[u8]) -> anyhow::Result<()> {
        Ok(framing::write_frame(&mut self.writer, payload).await?)
    }
}

impl RawSocket {
    /// Connect over a unix socket, performing the `b'J'` dialect handshake.
    pub async fn connect_unix(path: &Path) -> Result<RawSocket, ConnectError> {
        let mut stream =
            UnixStream::connect(path)
                .await
                .map_err(|source| ConnectError::Connect {
                    path: path.display().to_string(),
                    source,
                })?;
        stream
            .write_all(&[framing::DIALECT_BYTE])
            .await
            .map_err(|_| ConnectError::Handshake)?;
        let mut answer = [0u8; 1];
        stream
            .read_exact(&mut answer)
            .await
            .map_err(|_| ConnectError::Handshake)?;
        if answer[0] != framing::DIALECT_BYTE {
            return Err(ConnectError::Handshake);
        }
        let (reader, writer) = tokio::io::split(stream);
        Ok(Self::from_io(reader, writer))
    }

    /// Reassemble a raw socket from halves (the mirror of `into_parts`,
    /// for tests and re-aggregation after a split pump).
    pub fn from_parts(reader: ReadHalf<UnixStream>, writer: WriteHalf<UnixStream>) -> RawSocket {
        Self::from_io(reader, writer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn send_round_trips_request() {
        let ((mut conn, _handle), mut hub) = HubConnection::pair();
        tokio::spawn(async move {
            let frame = hub.read_frame().await.unwrap();
            let req: serde_json::Value = serde_json::from_slice(&frame).unwrap();
            let resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {"sessions": []}
            });
            hub.write_frame(&serde_json::to_vec(&resp).unwrap())
                .await
                .unwrap();
        });
        let result = conn.send(HubRequest::ListSessions).await.unwrap();
        assert_eq!(result["sessions"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn next_update_yields_notification() {
        let ((mut conn, _handle), mut hub) = HubConnection::pair();
        tokio::spawn(async move {
            let update = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s1",
                    "update": {"sessionUpdate": "agent_message_chunk"}
                }
            });
            hub.write_frame(&serde_json::to_vec(&update).unwrap())
                .await
                .unwrap();
        });
        let update = conn.next_update().await;
        assert!(update.is_some());
        let HubUpdate { session_id, .. } = update.unwrap();
        assert_eq!(session_id, "s1");
    }
}
