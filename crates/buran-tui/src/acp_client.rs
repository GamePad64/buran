//! The hub-client half of the TUI: locates (or spawns) a buran-hub, holds
//! the [`LocatedConnection`] open, and exposes the session to the UI loop.
//!
//! History: before Task 12 this module spawned a `buran serve` child and
//! spoke raw ACP stdio. The hub is now the sole ACP client of each agent;
//! the TUI is a hub subscriber speaking the length-delimited JSON dialect
//! (`buran_hub_client`): `session/prompt` moves turns, `session/update`
//! notifications carry text/tool events, and permission questions arrive
//! as `_buran/permissionRequest` notifications answered by
//! `_buran/permissionReply` (first reply wins hub-wide).
//!
//! The public surface the UI loop consumes is unchanged: `spawn` (now
//! "attach"), `next_event`, `prompt_detached`, `switch_session`,
//! `current_session_id`, `shutdown`, `list_sessions`.

use std::sync::Arc;

use buran_hub_client::locator;
use buran_hub_client::locator::LocatedConnection;
use buran_hub_client::protocol::{HubRequest, SessionNewParams};
use buran_hub_client::transport::HubUpdate;
use tokio::sync::{broadcast, mpsc, oneshot};

/// How the user answered the permission modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// First allow option (AllowOnce preferred over AllowAlways).
    Allow,
    /// The `allow_always` option; falls back to the first allow option
    /// when the agent offered no always-kind (same resolve-by-kind rule).
    AllowAlways,
    /// First reject option (RejectOnce preferred over RejectAlways).
    Reject,
    /// The `reject_always` option, with the same fallback.
    RejectAlways,
    /// Dismiss the question without choosing.
    Cancel,
}

/// The channel a UI answer travels on: (hub request id, the question
/// payload verbatim, choice). The question rides along so the reply
/// worker can resolve the option id by kind — the agent resolves the
/// outcome by option id, so a kind-only reply would be an implicit deny.
pub(crate) type ReplySink = mpsc::Sender<(i64, serde_json::Value, Answer)>;

/// One pending permission request, surfaced to the UI. The UI keeps it
/// until the user answers; `answer` forwards the choice to the client's
/// reply task, which sends `_buran/permissionReply` on the shared
/// connection.
#[derive(Debug, Clone)]
pub struct PermissionQuestion {
    /// Hub-wide request id — the `_buran/permissionReply` correlation key.
    request_id: i64,
    /// The agent's question payload verbatim (title inside).
    request: serde_json::Value,
    reply: Option<ReplySink>,
}

impl PermissionQuestion {
    /// The hub-wide request id and the raw question payload travel with
    /// the question; `reply` forwards the UI's choice to the shared
    /// connection's reply worker (`mpsc`, not `oneshot`: the worker
    /// holds the connection lock and serializes replies itself).
    /// A question for rendering tests: the answer channel goes nowhere.
    /// Doc-hidden so it never surfaces as real API (the only legitimate
    /// producer is the client's own question handling).
    #[doc(hidden)]
    #[allow(dead_code)]
    pub fn for_render_test(title: &str) -> Self {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        Self::new(1, serde_json::json!({ "title": title }), tx)
    }

    pub(crate) fn new(request_id: i64, request: serde_json::Value, reply: ReplySink) -> Self {
        Self {
            request_id,
            request,
            reply: Some(reply),
        }
    }

    /// Display title from the question payload (tool-call `title`, or a
    /// `title` field, or a generic fallback).
    pub fn title(&self) -> &str {
        self.request
            .get("title")
            .and_then(|t| t.as_str())
            .or_else(|| {
                self.request
                    .get("toolCall")
                    .and_then(|t| t.get("title"))
                    .and_then(|t| t.as_str())
            })
            .unwrap_or("tool call")
    }

    /// The request id this question answers (exposed for tests).
    pub fn request_id(&self) -> i64 {
        self.request_id
    }

    /// Resolves the question by forwarding the choice (matched by `kind`,
    /// never by position) to the reply task. A question with no option of
    /// the requested kind sends a cancel outcome. Idempotent: a second
    /// call on an already-answered question is a no-op.
    pub fn answer(&mut self, choice: Answer) {
        let Some(reply) = self.reply.take() else {
            return;
        };
        // Fire-and-forget: the reply task awaits the shared connection
        // lock; the UI loop must not block on it.
        let _ = reply.try_send((self.request_id, self.request.clone(), choice));
    }
}

/// One UI event: assistant text, replayed user text, or a permission
/// question. The UI is a plain `select!` over this stream, key events,
/// and the turn handle.
#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// Assistant message text.
    Text(String),
    /// User message text — seen only on the `session/load` replay path,
    /// where the agent re-sends prior turns as `UserMessageChunk` before
    /// the load response. Distinct from [`ClientEvent::Text`] so the
    /// transcript renders resumed user turns as the user's, not the
    /// assistant's.
    UserText(String),
    /// The agent asks which option to take; the UI answers through the
    /// question's `answer` method.
    Question(PermissionQuestion),
    /// A permission question was settled hub-wide (another subscriber
    /// won, or the forward failed): the modal must close.
    PermissionResolved { request_id: i64 },
    /// A tool call started (name = display title): visibility for
    /// `allow_all` policies where no permission modal asks.
    ToolCallStarted { title: String },
    /// A tool call resolved: status is "completed" or "failed"; `diff`
    /// carries a prepared diff view when the call changed a file.
    ToolCallFinished {
        call_id: String,
        status: String,
        diff: Option<crate::diff::DiffView>,
    },
    /// A chunk of live tool output (an MCP progress message forwarded by
    /// the agent as flat text content on a status-less ToolCallUpdate).
    ToolCallOutput { text: String },
    /// Context window usage after a completed turn (the agent's
    /// `UsageUpdate`): tokens in context and window size.
    Usage { used: u64, size: u64 },
    /// The agent's slash-command registry (an `available_commands_update`
    /// announcement): replaces the menu's rows wholesale.
    Commands(Vec<crate::ui::CommandRow>),
}

/// One row of the hub's session catalog (a `_buran/hubListSessions` entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubSessionRow {
    pub id: String,
    pub cwd: String,
    /// "live" or "dead".
    pub state: String,
    /// First user message (enriched catalog, ADR 0020); `None` on old hubs.
    pub title: Option<String>,
    /// RFC 3339 start stamp; empty string on registry rows without a
    /// transcript, normalized to `None` here.
    pub started_at: Option<String>,
    /// True when no hub-managed child exists (plain store row).
    pub archived: bool,
    /// Project identity from the catalog head (ADR 0020); `None` on old
    /// hubs and registry rows without a transcript.
    pub project_id: Option<String>,
}

/// One protocol event (a text chunk or a permission question);
/// `None` when the hub connection closed. The UI event loop awaits
/// this in its `select!` — no polling: every arrival is a real wake.
pub struct AcpClient {
    /// The shared hub connection. Request sends (`prompt`, replies,
    /// loads) go through it under a mutex; updates fan out via broadcast
    /// (see `buran_hub_client::transport`'s update ruling).
    conn: Arc<tokio::sync::Mutex<LocatedConnection>>,
    /// Interior mutability: `switch_session` replaces it after a
    /// successful load while the UI holds `&self` (the event loop never
    /// mutably borrows the client).
    session_id: std::sync::Mutex<String>,
    /// All inbound protocol traffic (chunks and questions), in arrival
    /// order, fed by the pump task.
    events: tokio::sync::Mutex<mpsc::Receiver<ClientEvent>>,
    /// Keeps the located hub alive when this TUI spawned it (private
    /// hub): dropping the guard kills the hub process.
    _provenance: Option<locator::HubProvenance>,
}

/// Convert one hub update envelope into zero or more UI events.
fn update_to_events(update: &HubUpdate, reply_tx: &ReplySink) -> Vec<ClientEvent> {
    let params = &update.payload;
    let mut out = Vec::new();
    match params.get("method").and_then(|m| m.as_str()) {
        Some("session/update") => {
            let inner = &params["params"]["update"];
            // `sessionUpdate` is the ACP discriminator; the chunk shapes
            // mirror the typed `SessionUpdate` variants in text form.
            match inner.get("sessionUpdate").and_then(|s| s.as_str()) {
                Some("agent_message_chunk") => {
                    if let Some(text) = inner
                        .get("content")
                        .and_then(|c| c.get("text"))
                        .and_then(|t| t.as_str())
                    {
                        out.push(ClientEvent::Text(text.to_string()));
                    }
                }
                Some("user_message_chunk") => {
                    if let Some(text) = inner
                        .get("content")
                        .and_then(|c| c.get("text"))
                        .and_then(|t| t.as_str())
                    {
                        out.push(ClientEvent::UserText(text.to_string()));
                    }
                }
                Some("available_commands_update") => {
                    // The agent's command registry (ADR 0006): rows feed the
                    // slash menu. Rows without a name are skipped — the menu
                    // filters by name prefix.
                    if let Some(commands) = inner.get("commands").and_then(|c| c.as_array()) {
                        let rows: Vec<crate::ui::CommandRow> = commands
                            .iter()
                            .filter_map(|c| {
                                let name = c.get("name")?.as_str()?;
                                Some(crate::ui::CommandRow {
                                    name: name.to_string(),
                                    description: c
                                        .get("description")
                                        .and_then(|d| d.as_str())
                                        .unwrap_or_default()
                                        .to_string(),
                                })
                            })
                            .collect();
                        if !rows.is_empty() {
                            out.push(ClientEvent::Commands(rows));
                        }
                    }
                }
                Some("tool_call") => {
                    let title = inner
                        .get("title")
                        .and_then(|t| t.as_str())
                        .filter(|t| !t.is_empty())
                        .or_else(|| inner.get("name").and_then(|n| n.as_str()))
                        .unwrap_or("tool");
                    out.push(ClientEvent::ToolCallStarted {
                        title: title.to_string(),
                    });
                }
                Some("tool_call_update") => {
                    // A status-less update carries flat text content: an
                    // MCP progress message forwarded by the agent.
                    let status = inner.get("status").and_then(|s| s.as_str());
                    match (status, inner.get("content")) {
                        (None, Some(content)) => {
                            if let Some(text) = content
                                .as_array()
                                .and_then(|rows| rows.first())
                                .and_then(|row| row.get("text"))
                                .and_then(|t| t.as_str())
                            {
                                out.push(ClientEvent::ToolCallOutput {
                                    text: text.to_string(),
                                });
                            }
                        }
                        _ => {
                            // The agent computed the file diff once on
                            // arrival (its ToolCallContent::Diff); the
                            // raw content block travels here verbatim.
                            // The agent's diff content is a JSON object
                            // ({path, oldText, newText}) serialized into
                            // the content text; parse it back into a view.
                            let diff = inner
                                .get("content")
                                .and_then(|c| c.get("text"))
                                .and_then(|t| t.as_str())
                                .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
                                .and_then(|v| {
                                    let old = v.get("oldText").and_then(|o| o.as_str());
                                    let new = v.get("newText").and_then(|n| n.as_str())?;
                                    let path =
                                        v.get("path").and_then(|p| p.as_str()).unwrap_or("file");
                                    Some(crate::diff::diff_lines(path, old, new))
                                });
                            out.push(ClientEvent::ToolCallFinished {
                                call_id: inner
                                    .get("toolCallId")
                                    .and_then(|i| i.as_str())
                                    .unwrap_or_default()
                                    .to_string(),
                                status: status.unwrap_or_default().to_string(),
                                diff,
                            });
                        }
                    }
                }
                Some("usage_update") => {
                    out.push(ClientEvent::Usage {
                        used: inner.get("used").and_then(|v| v.as_u64()).unwrap_or(0),
                        size: inner.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                    });
                }
                _ => {}
            }
        }
        Some("_buran/permissionRequest") => {
            let request_id = params["params"]["request_id"].as_i64().unwrap_or_default();
            let request = params["params"]["request"].clone();
            // The reply sink is cloned per question; the pump task owns
            // the receiver side.
            out.push(ClientEvent::Question(PermissionQuestion::new(
                request_id,
                request,
                reply_tx.clone(),
            )));
        }
        Some("_buran/permissionResolved") => {
            out.push(ClientEvent::PermissionResolved {
                // M1: snake_case, matching `_buran/permissionRequest`
                // and the webui consumer.
                request_id: params["params"]["request_id"].as_i64().unwrap_or_default(),
            });
        }
        _ => {}
    }
    out
}

impl AcpClient {
    /// Locates (or spawns) a hub, initializes the subscriber, and opens a
    /// session — fresh, or attached to a stored conversation via
    /// `session/load`, whose replayed `session/update` notifications flow
    /// through the same event stream as live turns.
    ///
    /// `hub` is the explicit socket pass-through (`--hub`); `None` uses the
    /// locator precedence (explicit > `BURAN_HUB_SOCKET` > state record >
    /// systemd > private spawn).
    ///
    /// FORK rides the hub protocol's `session/load { sessionId, fork }`:
    /// the hub spawns the child with `--fork <source transcript id>`, the
    /// child mints a NEW transcript, and the load response's `sessionId`
    /// is the fork's hub id — this client switches to it for every
    /// subsequent request. The returned note is `None` (no loss anymore).
    pub async fn spawn(
        hub: Option<&std::path::Path>,
        resume: Option<String>,
        fork: Option<String>,
    ) -> anyhow::Result<(Self, Option<String>)> {
        let (mut conn, provenance) = locator::locate(hub)
            .await
            .map_err(|e| anyhow::anyhow!("hub locate failed: {e}"))?;
        // initialize MUST precede every other method (same SDK rule the
        // stdio path followed): the hub registers this connection's
        // capabilities with its delegator here. The TUI declares no
        // fs/terminal: it is a pure viewer, and an undeclared capability
        // is the honest one.
        let _ = conn
            .send(HubRequest::Initialize {
                protocol_version: 1,
                client_capabilities: serde_json::json!({}),
            })
            .await
            .map_err(|e| anyhow::anyhow!("hub initialize failed: {e}"))?;

        let (event_tx, event_rx) = mpsc::channel::<ClientEvent>(256);
        let (reply_tx, reply_rx) = mpsc::channel::<(i64, serde_json::Value, Answer)>(16);
        let updates = conn.updates();
        let conn_arc = Arc::new(tokio::sync::Mutex::new(conn));
        tokio::spawn(update_pump(updates, event_tx, reply_tx));
        tokio::spawn(reply_worker(Arc::clone(&conn_arc), reply_rx));

        // "latest" resolves via `resolve_target` (the shared max-stem
        // rule over `_buran/hubListSessions` — the hub's registry is the
        // session authority, not $HOME).
        let session_id = match (&resume, &fork) {
            (Some(target), _) => {
                let resolved = resolve_target(&mut *conn_arc.lock().await, target).await?;
                attach(&mut *conn_arc.lock().await, &resolved).await?;
                resolved
            }
            (_, Some(target)) => {
                let resolved = resolve_target(&mut *conn_arc.lock().await, target).await?;
                // Fork: the hub mints a NEW hub session id for the child;
                // the response's `sessionId` is the id this client talks
                // to from now on (the source stays untouched/resumable).
                let response = conn_arc
                    .lock()
                    .await
                    .send(HubRequest::LoadSession {
                        session_id: resolved.clone(),
                        fork: true,
                    })
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!("session/load (fork) failed for '{resolved}': {e}")
                    })?;
                response["sessionId"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("fork response missing sessionId"))?
                    .to_string()
            }
            (None, None) => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
                let result = conn_arc
                    .lock()
                    .await
                    .send(HubRequest::NewSession(SessionNewParams {
                        cwd: cwd.display().to_string(),
                        mcp_servers: Vec::new(),
                    }))
                    .await
                    .map_err(|e| anyhow::anyhow!("session/new failed: {e}"))?;
                result["sessionId"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("session/new response missing sessionId"))?
                    .to_string()
            }
        };

        Ok((
            AcpClient {
                conn: conn_arc,
                session_id: std::sync::Mutex::new(session_id),
                events: tokio::sync::Mutex::new(event_rx),
                _provenance: Some(provenance),
            },
            None,
        ))
    }

    /// The hub's session catalog (the picker's source): id, cwd, state.
    pub async fn list_sessions(&self) -> anyhow::Result<Vec<HubSessionRow>> {
        let mut conn = self.conn.lock().await;
        list_sessions(&mut conn).await
    }

    /// Sends one user line in a detached task and returns the handle the
    /// UI awaits for the stop reason. Text chunks and permission
    /// questions do NOT flow through here — they arrive via `next_event`
    /// on their own `select!` arm while the turn runs, which is the whole
    /// point of detaching.
    pub fn prompt_detached(&self, text: String) -> TurnHandle {
        let conn = Arc::clone(&self.conn);
        // Snapshot at submit time: a session switch mid-turn cannot retarget
        // an in-flight prompt (the UI blocks switching while streaming).
        let session_id = self.session_id.lock().unwrap().clone();
        let (stop_tx, stop_rx) = oneshot::channel();
        tokio::spawn(async move {
            let result = conn
                .lock()
                .await
                .send(HubRequest::Prompt {
                    session_id,
                    blocks: vec![serde_json::json!({ "type": "text", "text": text })],
                })
                .await
                .map(|v| StopReason::from_wire(&v))
                .map_err(|error| anyhow::anyhow!("prompt failed: {error}"));
            let _ = stop_tx.send(result);
        });
        TurnHandle { stop_rx }
    }

    /// Cancels the in-flight turn on the CURRENT session: a fire-and-forget
    /// hub `session/cancel` request. The turn's `TurnHandle` still resolves
    /// (the agent answers the prompt with a `cancelled` stop reason), so
    /// the UI just sends this and keeps rendering.
    pub fn cancel(&self) {
        let conn = Arc::clone(&self.conn);
        let session_id = self.session_id.lock().unwrap().clone();
        tokio::spawn(async move {
            let _ = conn
                .lock()
                .await
                .send(HubRequest::Cancel { session_id })
                .await;
        });
    }

    /// Attaches to an already-stored session on the live connection and
    /// makes it the current one. Replay notifications the hub sends
    /// before the load response arrive through the same event stream as
    /// live turns (the update pump), so the caller drains `next_event`
    /// afterwards to rebuild the view.
    ///
    /// On failure the current session id is unchanged: a rejected load
    /// must not strand the UI pointing at a session the hub refused.
    pub async fn switch_session(&self, id: String) -> anyhow::Result<String> {
        let mut conn = self.conn.lock().await;
        attach(&mut conn, &id).await?;
        // The loaded id IS the session id (same rule as spawn's resume
        // path). Replaced only after the load succeeded, so a failure
        // above leaves prompts routed at the session that works.
        *self.session_id.lock().unwrap() = id.clone();
        Ok(id)
    }

    /// The session id prompts currently route to — the rollback anchor
    /// for a failed switch.
    pub fn current_session_id(&self) -> Option<String> {
        Some(self.session_id.lock().unwrap().clone())
    }

    /// Ends the TUI session: closing the socket detaches this subscriber;
    /// the hub (and its agent children) outlive the TUI.
    pub fn shutdown(self) {
        drop(self);
    }

    /// One protocol event; `None` when the hub connection closed.
    pub async fn next_event(&self) -> Option<ClientEvent> {
        let mut events = self.events.lock().await;
        events.recv().await
    }
}

/// `session/load` (plain resume) on the hub connection.
async fn attach(conn: &mut LocatedConnection, id: &str) -> anyhow::Result<()> {
    conn.send(HubRequest::LoadSession {
        session_id: id.to_string(),
        fork: false,
    })
    .await
    .map_err(|e| anyhow::anyhow!("session/load failed for '{id}': {e}"))?;
    Ok(())
}

/// Resolves a `--resume`/`--fork` target against the hub's catalog: an
/// explicit id passes through; "latest" picks the max session id over
/// `_buran/hubListSessions` (the hub's registry is the session authority,
/// not $HOME; uuidv7 ids sort chronologically). Extracted from `spawn`'s
/// resume arm so the multi-mode startup path (`--resume` as a startup
/// tab) reuses the same rule instead of copy-pasting it. On an empty
/// catalog "latest" is an error, never a silent fresh session.
pub(crate) async fn resolve_target(
    conn: &mut LocatedConnection,
    target: &str,
) -> anyhow::Result<String> {
    if target != "latest" {
        return Ok(target.to_string());
    }
    let catalog = list_sessions(conn).await?;
    catalog
        .iter()
        .map(|r| r.id.as_str())
        .max()
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("no stored sessions to resume"))
}

/// The catalog row for a resolved id (`None` on old hubs without the
/// enriched-catalog fields): the resumed slot's display title comes from
/// here, falling back to the id.
pub(crate) async fn catalog_title(conn: &mut LocatedConnection, id: &str) -> Option<String> {
    list_sessions(conn)
        .await
        .ok()?
        .into_iter()
        .find(|r| r.id == id)
        .and_then(|r| r.title)
}

/// The hub's catalog, for callers that hold only the locator connection
/// (the multi-loop loads it once at startup, alongside `--resume`
/// resolution — same connection, same dial).
pub(crate) async fn catalog_rows(
    conn: &mut LocatedConnection,
) -> anyhow::Result<Vec<HubSessionRow>> {
    list_sessions(conn).await
}

/// The hub's catalog.
async fn list_sessions(conn: &mut LocatedConnection) -> anyhow::Result<Vec<HubSessionRow>> {
    let result = conn
        .send(HubRequest::ListSessions)
        .await
        .map_err(|e| anyhow::anyhow!("hubListSessions failed: {e}"))?;
    Ok(rows_from_catalog(&result))
}

/// Maps the hub's catalog envelope into picker rows. Old hubs omit the
/// enriched-catalog fields (title/started_at/archived/project_id), so
/// every read defaults — a bare `{id, cwd}` row must still map. Split
/// out from `list_sessions` so the defaults are directly testable.
pub(crate) fn rows_from_catalog(result: &serde_json::Value) -> Vec<HubSessionRow> {
    let rows = result
        .get("sessions")
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();
    rows.into_iter()
        .filter_map(|v| {
            // The hub-level id (hub_id) drives prompt/load on the hub;
            // fall back to the row id (plain store row, ADR 0020).
            let id = match v.get("hub_id").and_then(|h| h.as_str()) {
                Some(h) => h,
                None => v.get("id")?.as_str()?,
            };
            Some(HubSessionRow {
                id: id.to_string(),
                cwd: v
                    .get("cwd")
                    .and_then(|c| c.as_str())
                    .unwrap_or("")
                    .to_string(),
                // Catalog rows (ADR 0020): state is "live"/"dead: …" or
                // null for a plain store row (archived).
                state: match v.get("state") {
                    Some(serde_json::Value::String(s)) if s.starts_with("dead") => "dead".into(),
                    Some(serde_json::Value::String(_)) => "live".to_string(),
                    _ => "archived".to_string(),
                },
                // Enriched catalog fields (ADR 0020): old hubs omit them,
                // so every read defaults. An empty started_at (registry
                // row with no transcript) carries no parseable instant.
                title: v.get("title").and_then(|t| t.as_str()).map(str::to_owned),
                started_at: v
                    .get("started_at")
                    .and_then(|t| t.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                archived: v.get("archived").and_then(|a| a.as_bool()).unwrap_or(false),
                project_id: v
                    .get("project_id")
                    .and_then(|p| p.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            })
        })
        .collect()
}

/// Long-running pump: broadcast updates → UI events. Exits when the
/// connection drops (the broadcast sender lives in the connection) or the
/// UI stops reading.
async fn update_pump(
    mut updates: broadcast::Receiver<HubUpdate>,
    event_tx: mpsc::Sender<ClientEvent>,
    reply_tx: ReplySink,
) {
    loop {
        match updates.recv().await {
            Ok(update) => {
                for event in update_to_events(&update, &reply_tx) {
                    // The turn's end event resolves the parked handle in
                    // addition to flowing to the UI: the marker paints
                    // only after the hub's quiet drain has flushed the
                    // tail chunks ahead of it.
                    if event_tx.send(event).await.is_err() {
                        return; // UI gone
                    }
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// The option kinds each user intent accepts, in preference order (same
/// resolve-by-kind rule the old ACP client applied: AllowOnce before
/// AllowAlways, RejectOnce before RejectAlways).
const OPTION_KINDS_ALLOW: &[&str] = &["allow_once", "allow_always"];
const OPTION_KINDS_REJECT: &[&str] = &["reject_once", "reject_always"];

/// Resolve the wire outcome for a user choice against the question the
/// hub broadcast: pick the FIRST option whose kind matches the intent and
/// carry BOTH its optionId and kind — the agent resolves by option id, so
/// a kind-only outcome would fall through to an implicit deny. No
/// matching option (or Cancel) yields a cancel outcome.
fn resolve_outcome(request: &serde_json::Value, choice: Answer) -> serde_json::Value {
    let kinds: &[&str] = match choice {
        Answer::Allow => OPTION_KINDS_ALLOW,
        // Always leads: the explicit always choice must not silently
        // resolve to a once option when both are on offer.
        Answer::AllowAlways => &["allow_always", "allow_once"],
        Answer::Reject => OPTION_KINDS_REJECT,
        Answer::RejectAlways => &["reject_always", "reject_once"],
        Answer::Cancel => &[],
    };
    let option = kinds.iter().find_map(|kind| {
        request
            .get("options")?
            .as_array()?
            .iter()
            .find(|o| o.get("kind").and_then(|k| k.as_str()) == Some(*kind))
            .cloned()
    });
    match option {
        Some(option) => serde_json::json!({
            "optionId": option["optionId"],
            "kind": option["kind"],
        }),
        None => serde_json::json!({ "kind": "cancel" }),
    }
}

/// The reply worker: UI answers → `_buran/permissionReply` frames on the
/// shared connection. The question payload rode the reply channel (the
/// pump saw it on the broadcast), so the outcome can carry the exact
/// optionId the agent minted.
async fn reply_worker(
    conn: Arc<tokio::sync::Mutex<LocatedConnection>>,
    mut reply_rx: mpsc::Receiver<(i64, serde_json::Value, Answer)>,
) {
    while let Some((request_id, request, choice)) = reply_rx.recv().await {
        let outcome = resolve_outcome(&request, choice);
        let result = conn
            .lock()
            .await
            .send(HubRequest::PermissionReply {
                request_id,
                outcome,
            })
            .await;
        // An error (already resolved elsewhere) is fine: first reply wins.
        if let Err(error) = result {
            tracing::debug!(request_id, %error, "permission reply rejected");
        }
    }
}

/// The turn outcome as the UI renders it (`[{StopReason:?}]` line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    Cancelled,
    Other(String),
}

impl StopReason {
    /// Read the stop reason off a `session/prompt` result. The ACP wire
    /// value is the snake_case `stopReason` string. Unused on the live
    /// path since turn-end moved to `_buran/turnFinished` (tests pin the
    /// wire shape).
    #[allow(dead_code)]
    fn from_wire(result: &serde_json::Value) -> StopReason {
        match result.get("stopReason").and_then(|s| s.as_str()) {
            Some("end_turn") => StopReason::EndTurn,
            Some("cancelled") => StopReason::Cancelled,
            other => StopReason::Other(other.unwrap_or("unknown").to_string()),
        }
    }
}

/// The awaitable result of one detached prompt turn.
pub struct TurnHandle {
    stop_rx: oneshot::Receiver<anyhow::Result<StopReason>>,
}

impl TurnHandle {
    /// Resolves with the turn's stop reason.
    pub async fn stop_reason(&mut self) -> anyhow::Result<StopReason> {
        (&mut self.stop_rx)
            .await
            .map_err(|error| anyhow::anyhow!("turn channel closed: {error}"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply_sink() -> (ReplySink, mpsc::Receiver<(i64, serde_json::Value, Answer)>) {
        mpsc::channel(16)
    }

    /// Fixture mirroring the hub's broadcast question: option ids are the
    /// agent's own, kinds are the contract.
    fn options_fixture() -> serde_json::Value {
        serde_json::json!({
            "title": "run tool",
            "options": [
                {"optionId": "always-7", "kind": "allow_always"},
                {"optionId": "once-3", "kind": "allow_once"},
                {"optionId": "no-9", "kind": "reject_once"}
            ]
        })
    }

    #[test]
    fn resolve_outcome_carries_the_matching_option_id() {
        // Allow prefers AllowOnce (first kind in the preference list) and
        // names its id — the agent resolves by optionId.
        assert_eq!(
            resolve_outcome(&options_fixture(), Answer::Allow),
            serde_json::json!({"optionId": "once-3", "kind": "allow_once"})
        );
        assert_eq!(
            resolve_outcome(&options_fixture(), Answer::Reject),
            serde_json::json!({"optionId": "no-9", "kind": "reject_once"})
        );
        // The explicit always choice resolves to the always option when
        // both kinds are on offer (the Cycle's "always" scope upgrade).
        assert_eq!(
            resolve_outcome(&options_fixture(), Answer::AllowAlways),
            serde_json::json!({"optionId": "always-7", "kind": "allow_always"})
        );
        // No reject_always in the fixture: RejectAlways falls back to the
        // first reject option (same resolve-by-kind preference chain).
        assert_eq!(
            resolve_outcome(&options_fixture(), Answer::RejectAlways),
            serde_json::json!({"optionId": "no-9", "kind": "reject_once"})
        );
        // Only AllowAlways on offer: Allow still resolves (second kind).
        let always_only = serde_json::json!({
            "options": [{"optionId": "always-7", "kind": "allow_always"}]
        });
        assert_eq!(
            resolve_outcome(&always_only, Answer::Allow),
            serde_json::json!({"optionId": "always-7", "kind": "allow_always"})
        );
        // No matching kind, or Cancel: cancel outcome.
        assert_eq!(
            resolve_outcome(&options_fixture(), Answer::Cancel),
            serde_json::json!({"kind": "cancel"})
        );
        assert_eq!(
            resolve_outcome(&serde_json::json!({ "options": [] }), Answer::Allow),
            serde_json::json!({"kind": "cancel"})
        );
    }

    #[test]
    fn available_commands_update_becomes_a_commands_event() {
        // The agent announces its command registry on newSession (ADR 0006);
        // the client must surface it or the slash menu never opens.
        let (reply_tx, _reply_rx) = reply_sink();
        let update = HubUpdate {
            session_id: "s1".into(),
            payload: serde_json::json!({
                "method": "session/update",
                "params": {"sessionId": "s1", "update": {
                    "sessionUpdate": "available_commands_update",
                    "commands": [
                        {"name": "compact", "description": "Summarize the session"},
                        {"name": "skills", "description": "List skills"}
                    ]
                }}
            }),
        };
        let events = update_to_events(&update, &reply_tx);
        assert_eq!(events.len(), 1);
        let ClientEvent::Commands(rows) = &events[0] else {
            panic!("expected Commands");
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "compact");
        assert_eq!(rows[0].description, "Summarize the session");
    }

    #[test]
    fn update_to_events_maps_chunks_and_questions() {
        let (reply_tx, mut reply_rx) = reply_sink();
        let chunk = HubUpdate {
            session_id: "s1".into(),
            payload: serde_json::json!({
                "method": "session/update",
                "params": {"sessionId": "s1", "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "hi"}
                }}
            }),
        };
        let events = update_to_events(&chunk, &reply_tx);
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], ClientEvent::Text(t) if t == "hi"));

        let user = HubUpdate {
            session_id: "s1".into(),
            payload: serde_json::json!({
                "method": "session/update",
                "params": {"sessionId": "s1", "update": {
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": "prior"}
                }}
            }),
        };
        assert!(matches!(
            update_to_events(&user, &reply_tx)[0],
            ClientEvent::UserText(_)
        ));

        let question = HubUpdate {
            session_id: "s1".into(),
            payload: serde_json::json!({
                "method": "_buran/permissionRequest",
                "params": {"request_id": 7, "sessionId": "s1", "request": {
                    "title": "run tool",
                    "options": [
                        {"optionId": "a", "kind": "allow_once"},
                        {"optionId": "r", "kind": "reject_once"}
                    ]
                }}
            }),
        };
        let events = update_to_events(&question, &reply_tx);
        let ClientEvent::Question(mut q) = events.into_iter().next().unwrap() else {
            panic!("expected Question");
        };
        assert_eq!(q.request_id(), 7);
        assert_eq!(q.title(), "run tool");

        // Answering forwards (request id, question payload, choice) on
        // the reply channel — the payload rides along so the worker can
        // resolve the optionId by kind.
        q.answer(Answer::Allow);
        let (id, request, choice) = reply_rx.try_recv().unwrap();
        assert_eq!(id, 7);
        assert_eq!(choice, Answer::Allow);
        assert_eq!(
            resolve_outcome(&request, choice),
            serde_json::json!({"optionId": "a", "kind": "allow_once"})
        );

        // A second answer is a no-op (idempotent).
        q.answer(Answer::Reject);
        assert!(reply_rx.try_recv().is_err());
    }

    #[test]
    fn stop_reason_reads_the_wire_shape() {
        assert_eq!(
            StopReason::from_wire(&serde_json::json!({"stopReason": "end_turn"})),
            StopReason::EndTurn
        );
        assert_eq!(
            StopReason::from_wire(&serde_json::json!({})),
            StopReason::Other("unknown".into())
        );
    }
}
