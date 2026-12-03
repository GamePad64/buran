//! HTTP surface: embedded statics, REST sessions, WS envelope bridge, and
//! the restricted fs endpoints.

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
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, broadcast};

use crate::fs_server::{self, FsError};

/// Embedded static assets (`assets/`, placeholder until Task 11).
#[derive(RustEmbed)]
#[folder = "assets/"]
struct Assets;

/// Outbound envelope: webui → browser.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutEnvelope {
    SessionUpdate {
        session_id: String,
        #[serde(flatten)]
        payload: serde_json::Value,
    },
    PermissionRequest {
        session_id: String,
        request_id: i64,
        #[serde(flatten)]
        payload: serde_json::Value,
    },
    PermissionResolved {
        session_id: String,
        request_id: i64,
        #[serde(flatten)]
        payload: serde_json::Value,
    },
    Sessions {
        sessions: Vec<serde_json::Value>,
    },
}

/// Inbound envelope: browser → webui.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InEnvelope {
    Prompt {
        session_id: String,
        blocks: Vec<serde_json::Value>,
    },
    Cancel {
        session_id: String,
    },
    Permission {
        session_id: String,
        request_id: i64,
        outcome: serde_json::Value,
    },
    NewSession {
        cwd: String,
    },
    Attach {
        session_id: String,
    },
    Detach {
        session_id: String,
    },
}

/// A session the hub tracks, as the REST layer serves it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub cwd: String,
}

/// Hub-facing side the WS bridge talks through. Production wires a real
/// `HubConnection` pump into it; tests inject fakes. Splitting send
/// (browser → hub requests) from the update broadcast (hub → browsers)
/// keeps the WS handler simple and single-direction per socket half.
///
/// Envelope dialect note for the SPA author (Task 11): the browser ↔ webui
/// envelope field casing is **snake_case** (`session_id`, `request_id`);
/// the hub JSON-RPC protocol itself is **camelCase** (`sessionId`,
/// `requestId` on the wire). The translation happens entirely inside the
/// webui — the SPA only ever sees snake_case.
pub trait HubLink: Send + Sync + 'static {
    /// Forward a browser envelope to the hub (as [`buran_hub_client::HubRequest`]-shaped traffic).
    fn forward(
        &self,
        envelope: InEnvelope,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>>;
}

/// Inbox of sessions learned from hub responses, drained by AppState into
/// the shared session map (`HashMap<SessionId, SessionInfo>` shape).
pub type Registry = Arc<Mutex<Vec<SessionInfo>>>;

/// App state shared by all handlers.
#[derive(Clone)]
pub struct AppState {
    /// Broadcast channel every attached browser socket subscribes to.
    pub events: broadcast::Sender<OutEnvelope>,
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
/// update stream and re-shapes every hub notification into an
/// [`OutEnvelope`] on `events`, so connected browsers receive
/// session updates and permission traffic without polling.
///
/// The hub socket dialect delivers NAMED JSON-RPC notifications
/// (`session/update`, `_buran/permissionRequest`,
/// `_buran/permissionResolved`, `_buran/sessionUpdated`); `HubUpdate`
/// carries the raw envelope as `payload`. Translation per shape:
/// - `session/update` → `SessionUpdate` (the inner `update` object
///   flattened per the SPA contract);
/// - `_buran/permissionRequest` → `PermissionRequest` (session and
///   request id lifted from the params);
/// - `_buran/permissionResolved` → `PermissionResolved` (same);
/// - anything else (`_buran/sessionUpdated`, unknown methods) → skipped:
///   the v1 browser envelope has no shape for them, and inventing one
///   here would leak hub-internal naming into the SPA contract.
///
/// Snake_case rule: the browser channel is `session_id`/`request_id`
/// (the hub wire is camelCase); the translation happens HERE (the SPA
/// never sees hub casing). A broadcast with no receivers (no browser
/// attached) is fine — `send` errors are ignored.
pub fn pump_hub_updates(
    mut updates: tokio::sync::broadcast::Receiver<buran_hub_client::transport::HubUpdate>,
    events: tokio::sync::broadcast::Sender<OutEnvelope>,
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
            if let Some(envelope) = translate_hub_update(&update) {
                // A send error means no browser is attached yet — a no-op,
                // not a fault.
                let _ = events.send(envelope);
            }
        }
    })
}

/// Translate ONE hub update into zero or one browser envelope (the
/// pure seam [`pump_hub_updates`] loops over; unit-testable without a
/// broadcast channel).
pub fn translate_hub_update(
    update: &buran_hub_client::transport::HubUpdate,
) -> Option<OutEnvelope> {
    let payload = &update.payload;
    let method = payload.get("method").and_then(|m| m.as_str());
    let params = payload
        .get("params")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let session_id = params
        .get("sessionId")
        .and_then(|s| s.as_str())
        .unwrap_or(&update.session_id)
        .to_string();
    match method {
        Some("session/update") => Some(OutEnvelope::SessionUpdate {
            session_id,
            payload: params
                .get("update")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        }),
        Some("_buran/permissionRequest") => Some(OutEnvelope::PermissionRequest {
            session_id: params
                .get("session_id")
                .and_then(|s| s.as_str())
                .unwrap_or(&session_id)
                .to_string(),
            request_id: params
                .get("request_id")
                .and_then(|r| r.as_i64())
                .unwrap_or(0),
            payload: params
                .get("request")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        }),
        Some("_buran/permissionResolved") => Some(OutEnvelope::PermissionResolved {
            session_id,
            request_id: params
                .get("request_id")
                .and_then(|r| r.as_i64())
                .unwrap_or(0),
            payload: params
                .get("choice")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        }),
        _ => None,
    }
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

#[derive(Debug, Deserialize)]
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

#[derive(Debug, Deserialize)]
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

/// One browser connection: reads inbound envelopes, forwards to the hub,
/// and pumps broadcast envelopes back out. Subscriptions are tracked
/// server-side so a browser only receives updates for attached sessions.
async fn ws_session(st: AppState, mut socket: WebSocket) {
    let browser_id = st.next_browser_id().await;
    let mut rx = st.events.subscribe();
    loop {
        tokio::select! {
            inbound = socket.recv() => {
                let Some(Ok(Message::Text(text))) = inbound else { break };
                let Ok(env) = serde_json::from_str::<InEnvelope>(&text) else {
                    let _ = socket.send(Message::Text(
                        serde_json::to_string(&serde_json::json!({
                            "type": "error", "message": "unrecognized envelope"
                        })).unwrap().into(),
                    )).await;
                    continue;
                };
                // Track attach/detach server-side.
                match &env {
                    InEnvelope::Attach { session_id } => {
                        st.subscriptions
                            .lock()
                            .await
                            .entry(browser_id)
                            .or_default()
                            .insert(session_id.clone());
                    }
                    InEnvelope::Detach { session_id } => {
                        if let Some(set) = st.subscriptions.lock().await.get_mut(&browser_id) {
                            set.remove(session_id);
                        }
                    }
                    _ => {}
                }
                if st.hub.forward(env).await.is_err() {
                    break;
                }
            }
            outbound = rx.recv() => {
                let Ok(env) = outbound else { break };
                // Session-scoped envelopes go only to browsers attached to
                // that session; `Sessions` broadcasts go to everyone.
                let attached = st
                    .subscriptions
                    .lock()
                    .await
                    .get(&browser_id)
                    .cloned()
                    .unwrap_or_default();
                if !delivers_to(&env, &attached) {
                    continue;
                }
                let Ok(text) = serde_json::to_string(&env) else { break };
                if socket.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
        }
    }
    st.subscriptions.lock().await.remove(&browser_id);
}

fn envelope_session(env: &OutEnvelope) -> Option<&str> {
    match env {
        OutEnvelope::SessionUpdate { session_id, .. }
        | OutEnvelope::PermissionRequest { session_id, .. }
        | OutEnvelope::PermissionResolved { session_id, .. } => Some(session_id),
        OutEnvelope::Sessions { .. } => None,
    }
}

/// Should `env` be delivered to a browser subscribed to `attached`?
/// Session-scoped envelopes require the session in the subscription set;
/// global envelopes (`Sessions`) go to every browser regardless.
pub fn delivers_to(env: &OutEnvelope, attached: &HashSet<String>) -> bool {
    match envelope_session(env) {
        Some(session_id) => attached.contains(session_id),
        None => true,
    }
}
