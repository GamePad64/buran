//! HTTP surface: embedded statics, REST sessions, JSON-RPC-over-WS bridge,
//! and the restricted fs endpoints.
//!
//! The browser ↔ webui WS channel speaks JSON-RPC 2.0: the browser sends
//! requests (with `id`), the webui answers `result`/`error` with the same
//! `id` and emits notifications (no `id`) for hub-driven events. The
//! webui never calls the browser — requests flow one way only; the
//! double-ended property is a future extension, not v1.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::get;
use rust_embed::RustEmbed;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast};

use crate::fs_server::{self, FsError};

/// Embedded static assets (`assets/`, placeholder until Task 11).
#[derive(RustEmbed)]
#[folder = "assets/"]
struct Assets;

/// A session the hub tracks, as the REST layer serves it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub cwd: String,
}

/// Hub-facing side the WS bridge talks through. Production wires a real
/// hub connection into it; tests inject fakes. `call` mirrors the hub
/// dialect's request/response shape: a named method + camelCase params in,
/// a JSON result out.
pub trait HubLink: Send + Sync + 'static {
    /// Forward a browser JSON-RPC request to the hub and await its result.
    fn call(
        &self,
        method: String,
        params: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<Value>> + Send + '_>>;
}

/// Inbox of sessions learned from hub responses, drained by AppState into
/// the shared session map (`HashMap<SessionId, SessionInfo>` shape).
pub type Registry = Arc<Mutex<Vec<SessionInfo>>>;

/// App state shared by all handlers.
#[derive(Clone)]
pub struct AppState {
    /// Broadcast channel every attached browser socket subscribes to.
    pub events: broadcast::Sender<Value>,
    /// Session id → cwd, backing the fs restriction and `/api/sessions`.
    pub sessions: Arc<Mutex<HashMap<String, SessionInfo>>>,
    /// Per-browser attached-session subscriptions (brief's
    /// `HashMap<BrowserId, HashSet<SessionId>>`); browser ids are assigned
    /// per WS connection.
    pub subscriptions: Arc<Mutex<HashMap<u64, HashSet<String>>>>,
    pub hub: Arc<dyn HubLink>,
    /// Handle the production [`HubLink`] clones so hub-learned sessions
    /// (`session/new` responses) land in the shared session map.
    pub hub_registry: Arc<Mutex<Vec<SessionInfo>>>,
    /// Web token gating `/api/*`; `None` allows all (loopback default).
    pub web_token: Option<String>,
    /// The hub's connectome link (`GET /api/qr` payload), `None` when the
    /// hub runs without `--connectome` — the endpoint then answers 404
    /// rather than inventing a link.
    pub connectome_link: Option<String>,
    next_browser_id: Arc<Mutex<u64>>,
}

impl AppState {
    pub fn new(hub: Arc<dyn HubLink>) -> Self {
        AppState::new_with_registry(hub, Arc::new(Mutex::new(Vec::new())))
    }

    /// Build state with an externally created registry — the production
    /// binary creates it first so `RealHubLink` and the state share it.
    pub fn new_with_registry(hub: Arc<dyn HubLink>, registry: Registry) -> Self {
        let (events, _) = broadcast::channel(256);
        let state = AppState {
            events,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            subscriptions: Arc::new(Mutex::new(HashMap::new())),
            hub_registry: registry,
            hub,
            web_token: None,
            connectome_link: None,
            next_browser_id: Arc::new(Mutex::new(0)),
        };
        state.drain_registry();
        state
    }

    /// Pump hub-learned sessions from the registry into the session map.
    /// Called after each WS forward; cheap (a lock + empty check).
    fn drain_registry(&self) {
        let registry = self.hub_registry.clone();
        let sessions = self.sessions.clone();
        tokio::spawn(async move {
            loop {
                let pending: Vec<SessionInfo> = {
                    let mut reg = registry.lock().await;
                    std::mem::take(&mut *reg)
                };
                if !pending.is_empty() {
                    let mut map = sessions.lock().await;
                    for info in pending {
                        map.insert(info.session_id.clone(), info);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });
    }

    /// Register a session (cwd learned from hub session/load or new).
    pub async fn add_session(&self, info: SessionInfo) {
        self.sessions
            .lock()
            .await
            .insert(info.session_id.clone(), info);
    }

    async fn next_browser_id(&self) -> u64 {
        let mut next = self.next_browser_id.lock().await;
        *next += 1;
        *next
    }
}

/// Production hub→browser pump (final-fix B2): drains a hub connection's
/// update stream and re-shapes every hub notification into a JSON-RPC
/// notification on `events`, so connected browsers receive session updates
/// and permission traffic without polling.
///
/// The hub socket dialect delivers NAMED JSON-RPC notifications
/// (`session/update`, `_buran/permissionRequest`,
/// `_buran/permissionResolved`, `_buran/sessionUpdated`); `HubUpdate`
/// carries the raw frame as `payload`. Mapping per shape:
/// - `session/update` → `session/update` (params carried through);
/// - `_buran/permissionRequest` → `permission/request`;
/// - `_buran/permissionResolved` → `permission/resolved`;
/// - anything else → passed through verbatim (the JSON-RPC envelope needs
///   no translation, and unknown hub methods stay inspectable in the SPA
///   console instead of vanishing at the webui boundary).
///
/// A broadcast with no receivers (no browser attached) is fine — `send`
/// errors are ignored.
pub fn pump_hub_updates(
    mut updates: tokio::sync::broadcast::Receiver<buran_hub_client::transport::HubUpdate>,
    events: tokio::sync::broadcast::Sender<Value>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let update = match updates.recv().await {
                Ok(u) => u,
                // Lagging is fine: the browser skips missed updates (the
                // hub broadcast channel's contract), never stalls.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            if let Some(notification) = translate_hub_update(&update) {
                // A send error means no browser is attached yet — a no-op,
                // not a fault.
                let _ = events.send(notification);
            }
        }
    })
}

/// Translate ONE hub update into a JSON-RPC notification (`None` only for
/// a frame without a `method` — a response reaching this pump would be a
/// hub-side bug). The pure seam [`pump_hub_updates`] loops over;
/// unit-testable without a broadcast channel.
pub fn translate_hub_update(update: &buran_hub_client::transport::HubUpdate) -> Option<Value> {
    let payload = &update.payload;
    let method = payload.get("method")?.as_str()?;
    let mut params = payload.get("params").cloned().unwrap_or(Value::Null);
    // Named permission params live directly on params (request_id is
    // snake_case on the hub wire); the fallback session tag covers frames
    // whose params omit `sessionId`.
    if params.get("sessionId").is_none()
        && !update.session_id.is_empty()
        && let Some(obj) = params.as_object_mut()
    {
        obj.insert("sessionId".into(), json!(update.session_id));
    }
    let method = match method {
        "session/update" => "session/update",
        "_buran/permissionRequest" => "permission/request",
        "_buran/permissionResolved" => "permission/resolved",
        other => other,
    };
    Some(json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    }))
}

/// The axum router; tests drive it with `tower::ServiceExt::oneshot`.
/// `/api/*` (REST + WS) is gated by the web token when one is configured;
/// statics stay open (the SPA shell carries no data).
pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/api/sessions", get(list_sessions))
        .route("/api/fs", get(read_fs).put(write_fs))
        .route("/api/qr", get(get_qr))
        .route("/api/ws", get(ws_upgrade))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::auth::api_auth,
        ));
    Router::new()
        .route("/", get(index))
        .route("/assets/{*path}", get(asset))
        .merge(api)
        .with_state(state)
}

/// The embedded `index.html`, decoded exactly once (no per-request leak).
static INDEX: std::sync::LazyLock<&'static str> = std::sync::LazyLock::new(|| {
    let asset = Assets::get("index.html").expect("index.html is embedded");
    // The embed bytes live in the binary for `'static`; decoding once and
    // leaking one Box is the cheapest way to hand Html a &'static str.
    let s: &'static str = Box::leak(
        String::from_utf8_lossy(&asset.data)
            .into_owned()
            .into_boxed_str(),
    );
    s
});

async fn index() -> Html<&'static str> {
    Html(*INDEX)
}

async fn asset(axum::extract::Path(path): axum::extract::Path<String>) -> Response {
    match Assets::get(&path) {
        Some(a) => (
            StatusCode::OK,
            [
                ("Content-Type", mime_for(&path)),
                ("Cache-Control", "no-cache"),
            ],
            a.data,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript",
        Some("css") => "text/css",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    }
}

async fn list_sessions(State(st): State<AppState>) -> Json<Vec<SessionInfo>> {
    Json(st.sessions.lock().await.values().cloned().collect())
}

/// `GET /api/qr`: the hub's connectome link as a standalone SVG (the SPA
/// Connect dialog embeds it). Token-gated with the rest of `/api`; 404
/// (not an invented link) when the hub runs without connectome.
async fn get_qr(State(st): State<AppState>) -> Response {
    match &st.connectome_link {
        #[cfg(feature = "connectome")]
        Some(link) => (
            StatusCode::OK,
            [("Content-Type", "image/svg+xml")],
            buran_connectome::qr::to_svg(link),
        )
            .into_response(),
        // Without the sibling dep the link cannot be drawn; the 404 text
        // names the feature, not the hub state (the hub may well have one).
        _ => (
            StatusCode::NOT_FOUND,
            "connectome QR rendering not built (connectome feature off)".to_string(),
        )
            .into_response(),
    }
}

#[derive(Debug, serde::Deserialize)]
struct FsQuery {
    session: String,
    path: String,
}

fn fs_error_status(e: &FsError) -> StatusCode {
    match e {
        FsError::OutsideCwd => StatusCode::FORBIDDEN,
        FsError::UnknownSession(_) | FsError::NotFound(_) => StatusCode::NOT_FOUND,
        FsError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn read_fs(State(st): State<AppState>, Query(q): Query<FsQuery>) -> Response {
    let cwd = st
        .sessions
        .lock()
        .await
        .get(&q.session)
        .map(|s| PathBuf::from(&s.cwd));
    let Some(cwd) = cwd else {
        return (
            StatusCode::NOT_FOUND,
            format!("unknown session {}", q.session),
        )
            .into_response();
    };
    match fs_server::read_file(&cwd, &q.path) {
        Ok(text) => (
            StatusCode::OK,
            [("Content-Type", "text/plain; charset=utf-8")],
            text,
        )
            .into_response(),
        Err(e) => (fs_error_status(&e), e.to_string()).into_response(),
    }
}

#[derive(Debug, serde::Deserialize)]
struct FsWriteQuery {
    session: String,
    path: String,
}

async fn write_fs(
    State(st): State<AppState>,
    Query(q): Query<FsWriteQuery>,
    body: String,
) -> Response {
    let cwd = st
        .sessions
        .lock()
        .await
        .get(&q.session)
        .map(|s| PathBuf::from(&s.cwd));
    let Some(cwd) = cwd else {
        return (
            StatusCode::NOT_FOUND,
            format!("unknown session {}", q.session),
        )
            .into_response();
    };
    match fs_server::write_file(&cwd, &q.path, &body) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (fs_error_status(&e), e.to_string()).into_response(),
    }
}

async fn ws_upgrade(State(st): State<AppState>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| ws_session(st, socket))
}

// --- JSON-RPC dispatch ---

/// Browser JSON-RPC method → hub wire method. The hub dialect is the ACP
/// method set plus `_buran/` extensions; the browser channel uses the same
/// names except for the permission reply, which the hub spells
/// `_buran/permissionReply`.
fn hub_method(browser_method: &str) -> Option<&'static str> {
    match browser_method {
        "session/new" => Some("session/new"),
        "session/load" => Some("session/load"),
        "session/prompt" => Some("session/prompt"),
        "session/cancel" => Some("session/cancel"),
        "session/set_mode" => Some("session/set_mode"),
        "session/set_model" => Some("session/set_model"),
        "permission/reply" => Some("_buran/permissionReply"),
        "session/list" => Some("_buran/hubListSessions"),
        _ => None,
    }
}

/// A parsed browser JSON-RPC request. `params` stays untyped here: the
/// dispatcher validates params per-method (typed param structs live with
/// their handlers).
#[derive(Debug, serde::Deserialize)]
pub struct RpcRequest {
    #[serde(default)]
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// A JSON-RPC response frame (webui → browser).
#[derive(Debug, Serialize)]
pub struct RpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

/// A JSON-RPC error object.
#[derive(Debug, Serialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcResponse {
    pub fn ok(id: Value, result: Value) -> Value {
        serde_json::to_value(RpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        })
        .expect("response serializes")
    }

    pub fn err(id: Value, code: i64, message: &str) -> Value {
        serde_json::to_value(RpcResponse {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.to_string(),
            }),
        })
        .expect("response serializes")
    }
}

/// `session/attach` / `session/detach` params (the browser's subscription
/// bookkeeping; handled locally, never forwarded to the hub).
#[derive(Debug, serde::Deserialize)]
pub struct AttachParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
}

/// Handle one inbound WS text frame. Non-JSON frames answer -32700;
/// frames without `method`/`id` answer -32600. Returns the response to
/// write back (always a JSON-RPC response object).
pub async fn handle_rpc_raw(st: &AppState, browser_id: u64, text: &str) -> Option<Value> {
    let parsed: Result<RpcRequest, _> = serde_json::from_str(text);
    let Ok(req) = parsed else {
        // Distinguish malformed JSON (-32700) from JSON that is not a
        // request shape (-32600) by whether the text parses at all.
        if serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok() {
            return Some(RpcResponse::err(
                Value::Null,
                -32600,
                "invalid request: missing id or method",
            ));
        }
        return Some(RpcResponse::err(Value::Null, -32700, "parse error"));
    };
    handle_rpc_call(st, browser_id, req).await
}

/// Dispatch one parsed browser JSON-RPC request against the hub link (plus
/// local attach/detach bookkeeping). Returns the response object.
pub async fn handle_rpc_call(st: &AppState, browser_id: u64, req: RpcRequest) -> Option<Value> {
    let id = req.id;
    match req.method.as_str() {
        // Local subscription bookkeeping: never reaches the hub.
        "session/attach" | "session/detach" => {
            let Ok(p) = serde_json::from_value::<AttachParams>(req.params) else {
                return Some(RpcResponse::err(
                    id,
                    -32602,
                    "invalid params: sessionId required",
                ));
            };
            let mut subs = st.subscriptions.lock().await;
            let set = subs.entry(browser_id).or_default();
            if req.method == "session/attach" {
                set.insert(p.session_id);
            } else {
                set.remove(&p.session_id);
            }
            Some(RpcResponse::ok(id, Value::Null))
        }
        _ => {
            let Some(hub_method) = hub_method(&req.method) else {
                return Some(RpcResponse::err(id, -32601, "method not found"));
            };
            match st.hub.call(hub_method.to_string(), req.params).await {
                Ok(result) => Some(RpcResponse::ok(id, result)),
                Err(e) => Some(RpcResponse::err(id, -32000, &e.to_string())),
            }
        }
    }
}

/// One browser connection: reads JSON-RPC requests, forwards to the hub,
/// and pumps JSON-RPC notifications back out. Subscriptions are tracked
/// server-side so a browser only receives updates for attached sessions.
async fn ws_session(st: AppState, mut socket: WebSocket) {
    let browser_id = st.next_browser_id().await;
    let mut rx = st.events.subscribe();
    loop {
        tokio::select! {
            inbound = socket.recv() => {
                let Some(Ok(Message::Text(text))) = inbound else { break };
                let Some(response) = handle_rpc_raw(&st, browser_id, &text).await else {
                    continue;
                };
                let Ok(text) = serde_json::to_string(&response) else { break };
                if socket.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            outbound = rx.recv() => {
                let Ok(notification) = outbound else { break };
                // Session-scoped notifications go only to browsers attached
                // to that session; global ones go to everyone.
                let attached = st
                    .subscriptions
                    .lock()
                    .await
                    .get(&browser_id)
                    .cloned()
                    .unwrap_or_default();
                if !delivers_to(&notification, &attached) {
                    continue;
                }
                let Ok(text) = serde_json::to_string(&notification) else { break };
                if socket.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
        }
    }
    st.subscriptions.lock().await.remove(&browser_id);
}

/// Should the notification `v` be delivered to a browser subscribed to
/// `attached`? Session-scoped notifications (a `sessionId` in params)
/// require the session in the subscription set; global ones (no
/// `sessionId`) go to every browser regardless.
pub fn delivers_to(v: &Value, attached: &HashSet<String>) -> bool {
    match v["params"]["sessionId"].as_str() {
        Some(session_id) => attached.contains(session_id),
        None => true,
    }
}
