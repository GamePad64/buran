//! HTTP surface: embedded statics, REST sessions, WS envelope bridge, and
//! the restricted fs endpoints.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{Request, StatusCode};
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
pub trait HubLink: Send + Sync + 'static {
    /// Forward a browser envelope to the hub (as [`buran_hub_client::HubRequest`]-shaped traffic).
    fn forward(
        &self,
        envelope: InEnvelope,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>>;
}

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
    next_browser_id: Arc<Mutex<u64>>,
}

impl AppState {
    pub fn new(hub: Arc<dyn HubLink>) -> Self {
        let (events, _) = broadcast::channel(256);
        AppState {
            events,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            subscriptions: Arc::new(Mutex::new(HashMap::new())),
            hub,
            next_browser_id: Arc::new(Mutex::new(0)),
        }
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

/// The axum router; tests drive it with `tower::ServiceExt::oneshot`.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/assets/{*path}", get(asset))
        .route("/api/sessions", get(list_sessions))
        .route("/api/fs", get(read_fs).put(write_fs))
        .route("/api/ws", get(ws_upgrade))
        .with_state(state)
}

async fn index() -> Html<&'static str> {
    let asset = Assets::get("index.html").expect("index.html is embedded");
    // The embed is compile-time; transmute the borrowed bytes to 'static'
    // lifetime (they live in the binary).
    let s: &'static str = Box::leak(
        String::from_utf8_lossy(&asset.data)
            .into_owned()
            .into_boxed_str(),
    );
    Html(s)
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
                if let Some(sid) = envelope_session(&env) {
                    let attached = st
                        .subscriptions
                        .lock()
                        .await
                        .get(&browser_id)
                        .is_some_and(|s| s.contains(sid));
                    if !attached {
                        continue;
                    }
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

#[allow(dead_code)]
fn unused_request_marker(_: &Request<()>) {}
