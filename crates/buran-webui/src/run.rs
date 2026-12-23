//! Library entry of the web shell (ADR 0022): `buran webui` in the
//! monolith and the deprecated `buran-webui` binary wrapper both run
//! [`run`] — one handler, no drift. Locates (or spawns) a hub, then
//! serves the web shell. Non-loopback binds without a web token
//! auto-generate one and print it on stderr — the browser must present
//! it or the request is refused.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::http::{AppState, HubLink, SessionInfo};
use buran_hub_client::locator;
use serde_json::Value;

/// CLI surface of the webui (mirrored by the monolith's `webui`
/// subcommand): hub socket override, HTTP listen address, shared web
/// token.
#[derive(Debug, Clone)]
pub struct WebuiArgs {
    /// Hub socket path override (default: locator precedence).
    pub hub: Option<PathBuf>,
    /// HTTP listen address.
    pub listen: SocketAddr,
    /// Shared web token; auto-generated and printed on stderr for
    /// non-loopback binds when omitted.
    pub web_token: Option<String>,
}

impl Default for WebuiArgs {
    fn default() -> Self {
        Self {
            hub: None,
            listen: SocketAddr::from(([127, 0, 0, 1], 8090)),
            web_token: None,
        }
    }
}

/// Production hub link: sends browser JSON-RPC requests to the located
/// hub connection (method + camelCase params pass near-verbatim) and
/// feeds hub-learned sessions (`session/new` responses) into the webui's
/// session registry via the shared `hub_registry` handle.
pub struct RealHubLink {
    conn: Mutex<buran_hub_client::locator::LocatedConnection>,
    /// Sessions learned from hub responses are pushed here; AppState's
    /// registry pump moves them into the shared session map.
    registry: Arc<Mutex<Vec<SessionInfo>>>,
}

impl HubLink for RealHubLink {
    fn call(
        &self,
        method: String,
        params: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<Value>> + Send + '_>>
    {
        let req = hub_request(&method, params);
        let conn = &self.conn;
        let registry = self.registry.clone();
        Box::pin(async move {
            let mut conn = conn.lock().await;
            let result = conn.send(req).await?;
            // A session/new response carries the fresh session id + cwd;
            // push it into the shared registry so the session is fs-able
            // and listable without a restart (the AppState pump drains it).
            if let (Some(sid), Some(cwd)) = (
                result.get("sessionId").and_then(|s| s.as_str()),
                result.get("cwd").and_then(|c| c.as_str()),
            ) {
                tracing::info!(session = sid, cwd, "hub created session");
                registry.lock().await.push(SessionInfo {
                    session_id: sid.to_string(),
                    cwd: cwd.to_string(),
                });
            }
            Ok(result)
        })
    }
}

/// Browser JSON-RPC method + params → a typed [`HubRequest`]. Called only
/// with methods `handle_rpc_call` already routed through the pinned
/// mapping; unknown names fall back to ListSessions (unreachable in the
/// wired path).
fn hub_request(method: &str, params: Value) -> buran_hub_client::protocol::HubRequest {
    use buran_hub_client::protocol::{HubRequest, SessionNewParams};
    match method {
        "session/new" => HubRequest::NewSession(SessionNewParams {
            cwd: params
                .get("cwd")
                .and_then(|c| c.as_str())
                .unwrap_or_default()
                .to_string(),
            mcp_servers: params
                .get("mcpServers")
                .and_then(|m| m.as_array())
                .cloned()
                .unwrap_or_default(),
        }),
        "session/load" => HubRequest::LoadSession {
            session_id: params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            fork: params
                .get("fork")
                .and_then(|f| f.as_bool())
                .unwrap_or(false),
        },
        "session/prompt" => HubRequest::Prompt {
            session_id: params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            blocks: params
                .get("blocks")
                .and_then(|b| b.as_array())
                .cloned()
                .unwrap_or_default(),
        },
        "session/cancel" => HubRequest::Cancel {
            session_id: params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
        },
        "session/set_mode" => HubRequest::SetSessionMode {
            session_id: params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            mode_id: params
                .get("modeId")
                .and_then(|m| m.as_str())
                .unwrap_or_default()
                .to_string(),
        },
        "session/set_model" => HubRequest::SetSessionModel {
            session_id: params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string(),
            model_id: params
                .get("modelId")
                .and_then(|m| m.as_str())
                .unwrap_or_default()
                .to_string(),
        },
        "_buran/permissionReply" => HubRequest::PermissionReply {
            request_id: params
                .get("request_id")
                .and_then(|r| r.as_i64())
                .unwrap_or(0),
            outcome: params.get("outcome").cloned().unwrap_or(Value::Null),
        },
        "_buran/hubListSessions" => HubRequest::ListSessions,
        other => {
            tracing::warn!(
                method = other,
                "unrouted hub method fell back to ListSessions"
            );
            HubRequest::ListSessions
        }
    }
}

/// Serve the web shell: locate (or spawn) a hub, then run the axum
/// app on `args.listen` until the process is stopped.
pub async fn run(args: WebuiArgs) -> anyhow::Result<()> {
    let (mut conn, _provenance) = locator::locate(args.hub.as_deref()).await?;
    let state_registry: crate::http::Registry = Arc::new(Mutex::new(Vec::new()));
    // Production hub→browser pump (final-fix B2): subscribe BEFORE any
    // traffic (the broadcast fan-out is created lazily at the first
    // `updates()` call — earlier updates only reach `next_update`), then
    // spawn the task translating hub notifications into browser
    // JSON-RPC notifications.
    let updates = conn.updates();
    // Sync the session list once at startup over the SAME connection
    // (final-fix M4: the old code located the hub a second time just for
    // this listing) — BEFORE the connection moves into the link.
    let initial = list_initial_sessions(&mut conn).await;
    // The hub's own connectome link for the SPA Connect dialog's QR.
    // Best-effort: a hub without `--connectome` errors, the endpoint
    // then 404s and the dialog explains instead of rendering nothing.
    let connectome_link = fetch_connectome_link(&mut conn).await;
    let hub: Arc<dyn HubLink> = Arc::new(RealHubLink {
        conn: Mutex::new(conn),
        registry: state_registry.clone(),
    });
    let mut state = AppState::new_with_registry(hub, state_registry);
    state.connectome_link = connectome_link;
    // The state's broadcast channel is the pump's sink: everything the hub
    // emits lands on the same channel the WS handler fans out from.
    crate::pump_hub_updates(updates, state.events.clone());
    for s in initial {
        state
            .add_session(SessionInfo {
                session_id: s.0,
                cwd: s.1,
            })
            .await;
    }

    // Token policy: explicit token wins; loopback binds need none;
    // non-loopback without a token gets a fresh random one printed to
    // stderr (stdout is not used for logs anywhere in buran).
    let token = match args.web_token {
        Some(t) => Some(t),
        None => {
            if !args.listen.ip().is_loopback() {
                let t = generate_token();
                eprintln!("web token: {t}");
                Some(t)
            } else {
                None
            }
        }
    };
    state.web_token = token;

    let app = crate::router(state);
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!(listen = %args.listen, "buran-webui listening");
    axum::serve(listener, app).await?;
    Ok(())
}

/// The hub's published connectome link (the `/api/qr` payload), fetched
/// over the SAME connection. `None` when the hub answers with an error
/// (connectome off) — the endpoint then reports that honestly.
async fn fetch_connectome_link(
    conn: &mut buran_hub_client::locator::LocatedConnection,
) -> Option<String> {
    let result = conn
        .send(buran_hub_client::protocol::HubRequest::HubLink)
        .await
        .ok()?;
    result
        .get("link")
        .and_then(|l| l.as_str())
        .map(String::from)
}

/// Best-effort initial session list over an EXISTING connection (final-fix
/// M4: no second locate — the caller's connection already reached the hub).
/// On any failure the list is empty (the fs endpoints then 404 rather than
/// mis-restrict).
async fn list_initial_sessions(
    conn: &mut buran_hub_client::locator::LocatedConnection,
) -> Vec<(String, String)> {
    let result = conn
        .send(buran_hub_client::protocol::HubRequest::ListSessions)
        .await
        .unwrap_or(Value::Null);
    let sessions = result
        .get("sessions")
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();
    sessions
        .into_iter()
        .filter_map(|v| {
            Some((
                v.get("sessionId")?.as_str()?.to_string(),
                v.get("cwd")?.as_str()?.to_string(),
            ))
        })
        .collect()
}

/// Random hex token from the OS entropy source. No weak time+pid
/// fallback: `getrandom::fill` fails loud, and a constant/derivable token
/// on an exposed bind is worse than a startup error.
fn generate_token() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("OS entropy unavailable for the webui session token");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
