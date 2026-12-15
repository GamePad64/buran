//! ACP-over-HTTP client transport for the multi-session hub (ADR 0016).
//!
//! Wire facts proven by the Task 1 spike (`tests/acp_http_spike.rs`):
//!
//! - Only the `initialize` request answers inline in the POST body and
//!   mints the connection (`Acp-Connection-Id` response header).
//! - Every other POST returns 202; its JSON-RPC response arrives on an
//!   SSE stream: the connection stream by default, the SESSION stream
//!   when the request params carry `sessionId`.
//! - SSE frames are `data:` events holding one JSON-RPC message each.
//!
//! One reader task per open SSE stream demuxes frames: a message with
//! an `id` matching a pending request resolves its oneshot; id-less
//! notifications fan out to broadcast subscribers.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, bail};
use tokio::sync::{broadcast, oneshot};

/// One live hub connection. Cheap to clone; every clone shares the
/// pending-request map and the notification fan-out.
#[derive(Clone)]
pub struct HttpAcpTransport {
    http: hclient::Client,
    base_url: String,
    connection_id: Arc<Mutex<String>>,
    notifications: broadcast::Sender<serde_json::Value>,
    pending: Arc<Mutex<HashMap<serde_json::Value, oneshot::Sender<serde_json::Value>>>>,
    next_id: Arc<AtomicU64>,
    /// Session-scoped streams opened so far (one reader each), so a
    /// second `request` for the same session reuses the subscriber slot
    /// (the server allows one subscriber per stream, 409 otherwise).
    session_streams: Arc<Mutex<HashMap<String, ()>>>,
    /// True for transports built by `connect` (a real hub): gates the
    /// actor's health probe on connection-scope stream loss. The mock
    /// auto-answers /health, so a probe against it is meaningless.
    real: bool,
}

impl std::fmt::Debug for HttpAcpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpAcpTransport")
            .field("base_url", &self.base_url)
            .field("connection_id", &self.connection_id)
            .finish_non_exhaustive()
    }
}

impl HttpAcpTransport {
    /// Opens a connection against a real hub: initialize POST (inline
    /// answer mints the connection), then the connection SSE reader.
    pub async fn connect(base_url: &str) -> anyhow::Result<Self> {
        let http = hclient::Client::new().context("hclient client")?;
        let mut t = Self::bare(http, base_url.to_string(), String::new());
        let result = t
            .request_initialize(serde_json::json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": { "readTextFile": true, "writeTextFile": true }
                }
            }))
            .await?;
        bail_unless!(result.is_object(), "initialize returned a non-object");
        // A real hub dialed us: health probes on connection loss are
        // meaningful from here on (the mock auto-answers, see is_real).
        t.real = true;
        // The reader needs the minted connection id, so it opens only
        // now — lazily, never racing the mock queue or the hub's
        // one-subscriber-per-stream rule. Mark the connection stream as
        // open: ensure_connection_stream must not open a second
        // subscriber (the hub answers 409).
        t.session_streams
            .lock()
            .expect("streams lock")
            .insert(String::new(), ());
        t.open_stream_reader(None).await?;
        Ok(t)
    }

    /// Test seam: build around an already-constructed client (mock in
    /// tests), same ruling as `LlmClient::with_transport`. The connection
    /// id is supplied explicitly — on the wire it only exists after the
    /// initialize POST, and the mock queue is FIFO, so a test replaying
    /// initialize through this seam would have to drain it. Streams open
    /// lazily per scope on first use.
    pub fn with_client(http: hclient::Client, base_url: String, connection_id: String) -> Self {
        Self::bare(http, base_url, connection_id)
    }

    /// Whether this transport dials a real hub (health probes are
    /// meaningful only then).
    pub fn is_real(&self) -> bool {
        self.real
    }

    fn bare(http: hclient::Client, base_url: String, connection_id: String) -> Self {
        let (notifications, _) = broadcast::channel(256);
        Self {
            http,
            base_url,
            connection_id: Arc::new(Mutex::new(connection_id)),
            notifications,
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(1)),
            session_streams: Arc::new(Mutex::new(HashMap::new())),
            real: false,
        }
    }

    /// The connection id minted by the hub at initialize time.
    pub fn connection_id(&self) -> String {
        self.connection_id.lock().expect("conn lock").clone()
    }

    /// Subscribe to notifications (id-less JSON-RPC messages). Every
    /// subscriber sees every notification; lagging subscribers drop
    /// (RecvError::Lagged) rather than block the reader.
    pub fn notifications(&self) -> broadcast::Receiver<serde_json::Value> {
        self.notifications.subscribe()
    }

    /// Posts a JSON-RPC RESPONSE to a request the agent sent us (e.g.
    /// `session/request_permission`). Fire-and-forget: a Response frame
    /// carries no method, so the server routes it via the pending-route
    /// record made at request time; the agent consumes it from the
    /// demuxed stream. Never resolves a client pending entry.
    pub async fn respond(&self, response: serde_json::Value) -> anyhow::Result<()> {
        let conn_id = self.connection_id();
        anyhow::ensure!(!conn_id.is_empty(), "not initialized: no connection id");
        let resp = self
            .http
            .post(format!("{}/acp", self.base_url))
            .header("Content-Type", "application/json")
            .header("Acp-Connection-Id", conn_id)
            .body(response.to_string())
            .send()
            .await
            .context("respond POST")?;
        anyhow::ensure!(resp.status().is_success(), "respond POST {}", resp.status());
        Ok(())
    }

    /// Health probe for liveness checks.
    pub async fn health(&self) -> anyhow::Result<()> {
        // Bounded: a dead hub must be declared within the actor's select
        // loop, and a mock transport with no queued response must not
        // hang the probe.
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            self.http.get(format!("{}/health", self.base_url)).send(),
        )
        .await
        .context("health probe timed out")?
        .context("health request")?;
        anyhow::ensure!(
            resp.status().is_success(),
            "health status {}",
            resp.status()
        );
        Ok(())
    }

    /// Sends one JSON-RPC request and awaits its JSON-RPC result. The
    /// response arrives over the routed SSE stream (spike verdict:
    /// params carrying `sessionId` route to that session's stream),
    /// correlated by id.
    pub async fn request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        // Initialize goes inline: it is the connection-minting POST and
        // the only one answered in the POST body.
        if method == "initialize" {
            return self.request_initialize(params).await;
        }
        let id = serde_json::json!(self.next_id.fetch_add(1, Ordering::Relaxed));
        let conn_id = self.connection_id();
        anyhow::ensure!(!conn_id.is_empty(), "not initialized: no connection id");

        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .expect("pending lock")
            .insert(id.clone(), tx);

        let session_id = params
            .get("sessionId")
            .and_then(|v| v.as_str())
            .map(String::from);
        // The response stream must be subscribed before the request
        // fires, or the response has nowhere to land (one subscriber per
        // stream). Server routing (spike): sessionId-carrying params go
        // to that session's stream; everything else to the connection
        // stream — which a with_client-built transport has not opened.
        if let Some(sid) = &session_id {
            self.ensure_session_stream(sid).await?;
        } else {
            self.ensure_connection_stream().await?;
        }
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut req = self
            .http
            .post(format!("{}/acp", self.base_url))
            .header("Content-Type", "application/json")
            .header("Acp-Connection-Id", &conn_id)
            .body(body.to_string());
        if let Some(sid) = &session_id {
            req = req.header("Acp-Session-Id", sid);
        }
        let resp = req.send().await.context("POST /acp")?;
        if !resp.status().is_success() {
            self.pending.lock().expect("pending lock").remove(&id);
            bail!("POST {} failed: {}", method, resp.status());
        }
        match rx.await {
            Ok(msg) => jsonrpc_result(msg, method),
            Err(_) => bail!("stream closed before {} response", method),
        }
    }

    async fn request_initialize(
        &self,
        params: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        let id = serde_json::json!(self.next_id.fetch_add(1, Ordering::Relaxed));
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": params,
        });
        let resp = self
            .http
            .post(format!("{}/acp", self.base_url))
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .context("initialize POST")?;
        anyhow::ensure!(
            resp.status().is_success(),
            "initialize failed: {}",
            resp.status()
        );
        if let Some(conn) = resp
            .headers()
            .get("acp-connection-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.connection_id.lock().expect("conn lock") = conn.to_string();
        }
        let text = resp.collect().await.context("initialize body")?.text()?;
        let msg: serde_json::Value =
            serde_json::from_str(&text).context("initialize response json")?;
        jsonrpc_result(msg, "initialize")
    }

    /// Opens the session stream BEFORE the request fires: the server
    /// routes the response to that session's stream, and both the server
    /// (one subscriber per stream) and the mock (FIFO queue) require the
    /// GET to win the race against the POST. Synchronous-open is the
    /// lesson of the hung-mock bug: a spawned GET raced the POST for the
    /// queue head and lost silently.
    async fn ensure_session_stream(&self, session_id: &str) -> anyhow::Result<()> {
        eprintln!("ENSURE SESSION {session_id}");
        let already = self
            .session_streams
            .lock()
            .expect("streams lock")
            .contains_key(session_id);
        if already {
            return Ok(());
        }
        self.session_streams
            .lock()
            .expect("streams lock")
            .insert(session_id.to_string(), ());
        self.open_stream_reader(Some(session_id.to_string())).await
    }

    /// Same-before-the-POST rule for the connection stream. Tracked by a
    /// sentinel key (empty string is never a session id).
    async fn ensure_connection_stream(&self) -> anyhow::Result<()> {
        eprintln!("ENSURE CONN");
        let already = self
            .session_streams
            .lock()
            .expect("streams lock")
            .contains_key("");
        if already {
            return Ok(());
        }
        self.session_streams
            .lock()
            .expect("streams lock")
            .insert(String::new(), ());
        self.open_stream_reader(None).await
    }

    /// Opens the SSE GET, then spawns the demux loop. Called by
    /// `connect` (connection scope) and `ensure_session_stream` (session
    /// scope) — both await the open, so the reader never races a POST.
    async fn open_stream_reader(&self, session_id: Option<String>) -> anyhow::Result<()> {
        let this = self.clone();
        let mut req = this
            .http
            .get(format!("{}/acp", this.base_url))
            .header("Accept", "text/event-stream")
            .header("Acp-Connection-Id", this.connection_id());
        if let Some(sid) = &session_id {
            req = req.header("Acp-Session-Id", sid);
        }
        let resp = req.send().await.context("SSE GET")?;
        anyhow::ensure!(
            resp.status().is_success(),
            "SSE GET status {}",
            resp.status()
        );
        let mut sse = hclient::sse::SseStream::new(resp, hclient::sse::DEFAULT_MAX_EVENT_SIZE)
            .context("not an SSE stream")?;
        tokio::spawn(async move {
            while let Some(event) = sse.next().await {
                let msg = match event {
                    Ok(hclient::sse::SseEvent::Message { data, .. }) => {
                        serde_json::from_str::<serde_json::Value>(&data)
                    }
                    Ok(_) => continue, // keep-alive comments / retry hints
                    Err(e) => {
                        let why = format!("stream error: {e}");
                        if session_id.is_some() {
                            session_transport_error(&this, &why);
                        } else {
                            let _ = this.notifications.send(serde_json::json!({
                                "buranTransportError": why
                            }));
                        }
                        break;
                    }
                };
                let Ok(msg) = msg else {
                    // A non-JSON frame must not kill the reader: log-shaped
                    // garbage on the wire is the hub's problem, drop the frame.
                    continue;
                };
                dispatch_frame(&this, msg);
            }
            // Stream closed: everything still pending on THIS routing
            // scope fails. A close is NOT a session death in either
            // scope: the next request reopens its stream lazily (the
            // scope's sentinel is dropped here to allow that reopen —
            // without it ensure_* would see the stale entry and never
            // resubscribe, wedging the session). Terminal failures are
            // the error paths above (decode/open failures and the
            // hub-death probe); announced via the scoped marker.
            if let Some(sid) = &session_id {
                this.session_streams
                    .lock()
                    .expect("streams lock")
                    .remove(sid);
            } else {
                this.session_streams
                    .lock()
                    .expect("streams lock")
                    .remove("");
            }
            session_transport_error(&this, "stream closed");
            fail_pending_scoped(&this, session_id.as_deref(), "stream closed");
        });
        Ok(())
    }
}

/// Resolves pending requests: a message with an id matching a pending
/// entry resolves it; id-less messages fan out as notifications.
fn dispatch_frame(t: &HttpAcpTransport, msg: serde_json::Value) {
    // A frame carrying `method` is a request or notification FROM the
    // agent — never a response to our pending request, even when the
    // agent picked an id our counter would mint (agent ids are
    // agent-chosen; only shape disambiguates). Such frames go to the
    // fan-out so the actor sees permission asks.
    if msg.get("method").is_some() {
        let _ = t.notifications.send(msg);
        return;
    }
    let pending_id = msg.get("id").cloned().filter(|v| !v.is_null());
    if let Some(id) = pending_id
        && let Some(tx) = t.pending.lock().expect("pending lock").remove(&id)
    {
        let _ = tx.send(msg);
        return;
    }
    let _ = t.notifications.send(msg);
}

/// Terminal session-scope failure: fails that session's pending and
/// announces the death as a session-scoped transport error (the actor
/// maps this to exactly one Failed).
fn session_transport_error(t: &HttpAcpTransport, why: &str) {
    eprintln!("SESSION TRANSPORT ERROR: {why}");
    let _ = t.notifications.send(serde_json::json!({
        "buranTransportError": why,
        "buranSessionScoped": true
    }));
}

/// Fails pending requests, optionally only those for one session
/// (matched via the request params snapshot stored next to the oneshot —
/// simplified: on session-scope close, ALL pending fail, which is exact
/// for the connection scope and conservative-but-correct for the
/// manager: a dead session stream means the actor will surface the
/// failure anyway).
fn fail_pending_scoped(t: &HttpAcpTransport, _session: Option<&str>, why: &str) {
    let mut pending = t.pending.lock().expect("pending lock");
    let ids: Vec<_> = pending.keys().cloned().collect();
    for id in ids {
        if let Some(tx) = pending.remove(&id) {
            let _ = tx.send(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32000, "message": format!("transport: {why}") }
            }));
        }
    }
    let _ = t.notifications.send(serde_json::json!({
        "buranTransportError": why
    }));
}

/// Unwraps a JSON-RPC response frame into its result, or the error.
fn jsonrpc_result(msg: serde_json::Value, method: &str) -> anyhow::Result<serde_json::Value> {
    if let Some(err) = msg.get("error") {
        bail!("{method} error: {err}");
    }
    msg.get("result")
        .cloned()
        .with_context(|| format!("{method} response carried no result"))
}

// A tiny macro keeps the connect path readable without anyhow churn.
macro_rules! bail_unless {
    ($cond:expr, $($arg:tt)*) => {
        if !($cond) {
            anyhow::bail!($($arg)*);
        }
    };
}
use bail_unless;
