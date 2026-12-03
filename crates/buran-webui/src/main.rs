//! CLI entry: `buran-webui [--hub <socket>] [--listen 127.0.0.1:8090]
//! [--web-token <t>]`. Locates (or spawns) a hub, then serves the web
//! shell. Non-loopback binds without `--web-token` auto-generate a token
//! and print it on stderr — the browser must present it or the request is
//! refused.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use buran_hub_client::locator;
use buran_webui::http::{AppState, HubLink, SessionInfo};
use clap::Parser;
use tokio::sync::Mutex;

#[derive(Parser)]
#[command(name = "buran-webui", about = "Buran web UI server")]
struct Cli {
    /// Hub socket path override (default: locator precedence).
    #[arg(long)]
    hub: Option<PathBuf>,
    /// HTTP listen address.
    #[arg(long, default_value = "127.0.0.1:8090")]
    listen: SocketAddr,
    /// Shared web token; auto-generated and printed on stderr for
    /// non-loopback binds when omitted.
    #[arg(long)]
    web_token: Option<String>,
}

/// Production hub link: sends envelopes to the located hub connection and
/// feeds hub-learned sessions (`session/new` responses) into the webui's
/// session registry via the shared `hub_registry` handle.
struct RealHubLink {
    conn: Mutex<buran_hub_client::locator::LocatedConnection>,
    /// Sessions learned from hub responses are pushed here; AppState's
    /// registry pump moves them into the shared session map.
    registry: std::sync::Arc<Mutex<Vec<SessionInfo>>>,
}

impl HubLink for RealHubLink {
    fn forward(
        &self,
        envelope: buran_webui::InEnvelope,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>> {
        let req = match envelope {
            buran_webui::InEnvelope::Prompt { session_id, blocks } => {
                buran_hub_client::protocol::HubRequest::Prompt { session_id, blocks }
            }
            buran_webui::InEnvelope::Cancel { session_id } => {
                buran_hub_client::protocol::HubRequest::Cancel { session_id }
            }
            buran_webui::InEnvelope::Permission {
                request_id,
                outcome,
                ..
            } => buran_hub_client::protocol::HubRequest::PermissionReply {
                request_id,
                outcome,
            },
            buran_webui::InEnvelope::NewSession { cwd } => {
                buran_hub_client::protocol::HubRequest::NewSession(
                    buran_hub_client::protocol::SessionNewParams {
                        cwd,
                        mcp_servers: Vec::new(),
                    },
                )
            }
            // Attach/detach are webui-local subscription bookkeeping; there
            // is no hub-side request for them in the v1 dialect.
            buran_webui::InEnvelope::Attach { .. } | buran_webui::InEnvelope::Detach { .. } => {
                return Box::pin(std::future::ready(Ok(())));
            }
        };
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
            Ok(())
        })
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let (mut conn, _provenance) = locator::locate(cli.hub.as_deref()).await?;
    let state_registry: buran_webui::http::Registry = Arc::new(Mutex::new(Vec::new()));
    // Production hub→browser pump (final-fix B2): subscribe BEFORE any
    // traffic (the broadcast fan-out is created lazily at the first
    // `updates()` call — earlier updates only reach `next_update`), then
    // spawn the task translating hub notifications into browser
    // envelopes.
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
    buran_webui::pump_hub_updates(updates, state.events.clone());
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
    let token = match cli.web_token {
        Some(t) => Some(t),
        None => {
            if !cli.listen.ip().is_loopback() {
                let t = generate_token();
                eprintln!("web token: {t}");
                Some(t)
            } else {
                None
            }
        }
    };
    state.web_token = token;

    let app = buran_webui::router(state);
    let listener = tokio::net::TcpListener::bind(cli.listen).await?;
    tracing::info!(%cli.listen, "buran-webui listening");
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
        .unwrap_or(serde_json::Value::Null);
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

/// Random hex token from the OS entropy source.
fn generate_token() -> String {
    use std::fmt::Write;
    let bytes: [u8; 16] = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| {
            use std::io::Read;
            let mut buf = [0u8; 16];
            f.read_exact(&mut buf)?;
            Ok(buf)
        })
        .unwrap_or_else(|_| {
            // Fallback: time + pid entropy; weaker but better than a
            // constant token on an exposed bind.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let pid = std::process::id() as u128;
            (nanos ^ (pid << 64)).to_le_bytes()
        });
    let mut out = String::with_capacity(32);
    for b in bytes {
        write!(out, "{b:02x}").unwrap();
    }
    out
}
