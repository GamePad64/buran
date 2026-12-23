//! Session actor (plan Task 3): one task owning one hub session over
//! [`HttpAcpTransport`]. Owns the full session lifecycle — initialize is
//! the transport's job at `connect`; the actor does `session/new { cwd }`,
//! emits `Ready`, then (only after Ready) fires the optional initial
//! prompt — and translates hub notifications into [`ClientEvent`]s so the
//! UI event loop treats HTTP sessions exactly like stdio ones.
//!
//! The permission loop mirrors `acp_client`'s semantics (surface a
//! question, wait bounded, cancel on timeout/close) but talks raw
//! JSON-RPC: this transport has no SDK connection object to register
//! handlers on.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tokio::sync::mpsc;

use crate::acp_client::{Answer, ClientEvent, PermissionQuestion};
use crate::transport::HttpAcpTransport;

/// How long the actor waits for the UI's permission answer before
/// cancelling — same bound and reasoning as `acp_client`'s
/// `PERMISSION_UI_TIMEOUT` (a human reads the modal).
const PERMISSION_UI_TIMEOUT: Duration = Duration::from_secs(120);

/// Commands the UI can send into a running session.
#[derive(Debug)]
pub enum SessionCommand {
    /// One user turn.
    Prompt(String),
    /// Answer the currently open permission question (the UI holds the
    /// `PermissionQuestion` from the `Client` event).
    AnswerPermission {
        option_id: String,
        /// The request id the question was asked under; the actor needs
        /// it to address the response frame.
        request_id: serde_json::Value,
    },
    /// Cancel the in-flight turn (`session/cancel`).
    Cancel,
    /// Kill this session (task ends; the hub side tears down with the
    /// connection).
    Kill,
}

/// One event out of the actor.
#[derive(Debug)]
pub enum ActorEvent {
    /// `session/new` answered; the hub minted this session id.
    Ready { session_id: String },
    /// A UI-visible protocol event (text, tool calls, questions...).
    Client(ClientEvent),
    /// The turn's JSON-RPC response arrived (`stopReason` present):
    /// turn end. The manager derives Idle (focused) / TurnDone
    /// (background) from this.
    TurnEnded,
    /// Terminal transport failure. Exactly one; the actor ends after it.
    Failed(String),
}

/// What the actor's FIRST request is: `session/new { cwd }` for a fresh
/// session, `session/load { sessionId }` for a resume (the hub then
/// replays prior turns as `UserMessageChunk` notifications on the same
/// stream — `emit_client_event` already maps those to `UserText`), or
/// `session/load { sessionId, fork: true }` for a fork: the hub spawns
/// the child on a new transcript and the response's `sessionId` is the
/// fork's id (the replay arrives as assistant text, same stream).
#[derive(Debug, Clone)]
pub enum StartMode {
    New,
    Load(String),
    Fork(String),
}

/// A handle to one running session actor.
pub struct SessionHandle {
    cmds: mpsc::Sender<SessionCommand>,
    task: tokio::task::JoinHandle<()>,
}

impl SessionHandle {
    /// Starts the actor: first request per `mode` (`session/new` → or
    /// `session/load`) → `Ready` → optional initial prompt. Never buffers
    /// prompts before Ready (plan Review Focus #5). A JSON-RPC error from
    /// the first request (e.g. the hub's "session 'x' is already live")
    /// propagates as `Err` — the caller turns it into an Error row.
    pub async fn start(
        transport: Arc<HttpAcpTransport>,
        cwd: PathBuf,
        initial_prompt: Option<String>,
        events: mpsc::Sender<ActorEvent>,
        mode: StartMode,
    ) -> anyhow::Result<Self> {
        // Subscribe BEFORE the first request: the stream readers open
        // with that request, and broadcast frames dispatched before this
        // subscription would be lost (broadcast has no replay).
        let notifications = transport.notifications();
        // The load response rides the SESSION stream (params carry
        // sessionId), so replayed user-turn notifications queued ahead of
        // it on the same batch are seen by the subscriber opened above.
        let session_id = match &mode {
            StartMode::New => transport
                .request(
                    "session/new",
                    serde_json::json!({ "cwd": cwd.to_string_lossy(), "mcpServers": [] }),
                )
                .await?
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(String::from)
                .ok_or_else(|| anyhow::anyhow!("hub returned no sessionId"))?,
            StartMode::Load(id) => {
                transport
                    .request("session/load", serde_json::json!({ "sessionId": id }))
                    .await?
                    .get("sessionId")
                    .and_then(|v| v.as_str())
                    // Older hubs answer `{restored: true}` without the id
                    // echo: the requested id IS the session id then.
                    .unwrap_or(id)
                    .to_string()
            }
            StartMode::Fork(id) => {
                let response = transport
                    .request(
                        "session/load",
                        serde_json::json!({ "sessionId": id, "fork": true }),
                    )
                    .await?;
                // The fork's id is NOT the requested id: the hub minted a
                // new hub session for the child, and a missing echo here
                // is a protocol violation (an older hub would have
                // resumed the source) — fail loudly rather than prompt
                // the source under a fork heading.
                response
                    .get("sessionId")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .ok_or_else(|| anyhow::anyhow!("fork response missing sessionId"))?
            }
        };
        events
            .send(ActorEvent::Ready {
                session_id: session_id.clone(),
            })
            .await
            .ok()
            .context("event channel closed at Ready")?;

        let (cmd_tx, cmd_rx) = mpsc::channel::<SessionCommand>(16);
        let pending_questions: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));

        // Initial prompt strictly after Ready: it rides the same command
        // channel, so it can never overtake the session/new above.
        if let Some(text) = initial_prompt {
            cmd_tx.send(SessionCommand::Prompt(text)).await.ok();
        }

        let task = tokio::spawn(run_actor(
            transport,
            session_id,
            events,
            cmd_tx.clone(),
            cmd_rx,
            notifications,
            pending_questions,
        ));
        Ok(Self { cmds: cmd_tx, task })
    }

    /// Fire-and-forget command send (the UI never awaits the actor).
    /// Returns false when the actor cannot receive (dead task or full
    /// queue) — the manager surfaces that as an Error row via status.
    pub fn send(&self, cmd: SessionCommand) -> bool {
        self.cmds.try_send(cmd).is_ok()
    }

    /// Kills the actor task. Best effort: the hub-side session dies with
    /// the connection or the hub process.
    pub async fn kill(self) {
        self.cmds.send(SessionCommand::Kill).await.ok();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.task).await;
    }
}

async fn run_actor(
    transport: Arc<HttpAcpTransport>,
    session_id: String,
    events: mpsc::Sender<ActorEvent>,
    cmd_tx: mpsc::Sender<SessionCommand>,
    mut cmds: mpsc::Receiver<SessionCommand>,
    mut notifications: tokio::sync::broadcast::Receiver<serde_json::Value>,
    pending_questions: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
) {
    loop {
        tokio::select! {
            cmd = cmds.recv() => match cmd {
                None | Some(SessionCommand::Kill) => return,
                Some(SessionCommand::Prompt(text)) => {
                    // Spawned, not awaited: a blocking request here would
                    // keep the actor out of `select!` while the turn runs,
                    // so session-death notifications would sit unread
                    // until the turn's own request resolved. The error
                    // itself is NOT reported: a dying stream is reported
                    // exactly once by the notification path (Failed),
                    // and a per-turn transport error is that same death
                    // seen from the request side — reporting both would
                    // double-count.
                    let t = transport.clone();
                    let ev = events.clone();
                    let sid = session_id.clone();
                    tokio::spawn(async move {
                        // The turn's response IS the turn end (the hub
                        // parks it on the real outcome — the detached
                        // dispatch keeps the connection live during the
                        // turn). Transport errors surface here; a session
                        // update already flowed as notifications.
                        let outcome = t
                            .request("session/prompt", serde_json::json!({
                                "sessionId": sid,
                                "prompt": [{ "type": "text", "text": text }],
                            }))
                            .await;
                        match outcome {
                            Ok(result) => {
                                if result.get("stopReason").is_some() {
                                    let _ = ev.send(ActorEvent::TurnEnded).await;
                                }
                            }
                            Err(e) => {
                                // A clean-close error ("stream closed"
                                // / stream-open race with an idle
                                // close) is retryable by the next
                                // request; an open/decode failure is
                                // the session's death — one Failed.
                                let why = format!("{e:#}");
                                if !why.contains("stream closed")
                                    && !why.contains("SSE GET")
                                {
                                    let _ = ev.send(ActorEvent::Failed(why)).await;
                                }
                            }
                        }
                    });
                }
                Some(SessionCommand::Cancel) => {
                    let _ = transport
                        .request("session/cancel", serde_json::json!({ "sessionId": session_id }))
                        .await;
                }
                Some(SessionCommand::AnswerPermission { option_id, request_id }) => {
                    // A JSON-RPC RESPONSE (no `method`): the server routes
                    // it by the pending-route recorded when the agent's
                    // request arrived. Sending it as a Request would leave
                    // the agent's ask unanswered — a denial by timeout.
                    let response = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "result": {
                            "outcome": { "outcome": "selected", "optionId": option_id }
                        }
                    });
                    // Spawned: never block the select loop on the POST.
                    let t = transport.clone();
                    tokio::spawn(async move {
                        let _ = t.respond(response).await;
                    });
                }
            },
            notification = notifications.recv() => match notification {
                Ok(msg) => {
                    // A SESSION-scoped transport failure marker from the
                    // reader (that session's stream died) is terminal:
                    // exactly one Failed, then the actor ends — no spin.
                    // Connection-scope markers (conn stream closed) are
                    // announced but not terminal: the session's own
                    // stream stays alive.
                    if msg.get("buranTransportError").is_some()
                        && msg.get("buranSessionScoped").is_some()
                    {
                        let why = msg["buranTransportError"].as_str().unwrap_or("unknown");
                        // A plain "stream closed" is an idle close: the
                        // next request reopens the stream (the transport
                        // drops the scope's sentinel on close). Terminal
                        // failures are open/decode errors and the
                        // hub-death probe.
                        if why != "stream closed" {
                            let _ = events.send(ActorEvent::Failed(why.to_string())).await;
                            return;
                        }
                    }
                    // A CONNECTION-scope marker is not terminal by itself
                    // (its session stream may live on) — unless the hub
                    // is actually gone. Health probe decides: the hub
                    // death must surface as Failed, not leave the session
                    // Idle forever (multi_flow pins this).
                    // Only a real hub answers /health meaningfully; the
                    // mock auto-answers, so the probe runs on real
                    // transports only (hermetic tests use the
                    // session-scoped marker path).
                    if transport.is_real() && transport.health().await.is_err() {
                        let _ = events
                            .send(ActorEvent::Failed("hub is gone".into()))
                            .await;
                        return;
                    }
                    if let Some(reply_to) = permission_request(&msg) {
                        surface_question(&events, &cmd_tx, &reply_to, &msg, &pending_questions)
                            .await;
                    } else if msg.get("method").is_some() {
                        emit_client_event(&events, &msg).await;
                    } else if msg
                        .get("result")
                        .and_then(|r| r.get("stopReason"))
                        .is_some()
                    {
                        // Turn-end marker: the prompt's JSON-RPC response
                        // (parked by the hub on the turn's real outcome).
                        let _ = events.send(ActorEvent::TurnEnded).await;
                    }
                    // Responses without stopReason (session/new's
                    // response rides the fan too) carry nothing for the
                    // UI.
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    let _ = events
                        .send(ActorEvent::Failed("notification stream closed".into()))
                        .await;
                    return;
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    let _ = events
                        .send(ActorEvent::Failed(format!("notification lag: {n} dropped")))
                        .await;
                    return;
                }
            },
        }
    }
}

/// Is this frame an agent→client REQUEST we must answer (a permission
/// ask)? Returns its JSON-RPC id when so.
fn permission_request(msg: &serde_json::Value) -> Option<serde_json::Value> {
    if msg.get("method").and_then(|m| m.as_str()) == Some("session/request_permission") {
        msg.get("id").cloned().filter(|v| !v.is_null())
    } else {
        None
    }
}

/// Surfaces a permission request as a [`ClientEvent::Question`]. The
/// request id is remembered so `AnswerPermission` can be routed; the
/// bounded wait mirrors `acp_client` (cancel on timeout).
async fn surface_question(
    events: &mpsc::Sender<ActorEvent>,
    cmds: &mpsc::Sender<SessionCommand>,
    request_id: &serde_json::Value,
    msg: &serde_json::Value,
    pending_questions: &Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
) {
    let params = msg
        .get("params")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let _title = params
        .pointer("/toolCall/title")
        .and_then(|v| v.as_str())
        .unwrap_or("tool call")
        .to_string();
    // Branch acp_client's PermissionQuestion carries the hub request id
    // and the raw question payload; the reply is a `ReplySink`
    // (`mpsc::Sender<(i64, Value, Answer)>`), not a oneshot: the shared
    // connection owns the actual JSON-RPC response.
    let request_id_i64 = request_id.as_i64().unwrap_or_default();
    let (reply_tx, mut reply_rx) = mpsc::channel::<(i64, serde_json::Value, Answer)>(1);
    let _ = events
        .send(ActorEvent::Client(ClientEvent::Question(
            PermissionQuestion::new(request_id_i64, params, reply_tx),
        )))
        .await;
    // Bounded wait: an unanswered modal cancels, same as stdio — the hub
    // treats an unanswered request as denial (ADR 0002). A timed-out or
    // dropped question sends no reply at all.
    let resolved = tokio::time::timeout(PERMISSION_UI_TIMEOUT, reply_rx.recv()).await;
    if let Ok(Some((_, payload, answer))) = resolved {
        // Resolve the option id BY KIND from the question payload (the
        // agent answers outcomes by option id, never by position).
        let pick = |allow: bool| {
            payload
                .get("options")
                .and_then(|v| v.as_array())
                .and_then(|rows| {
                    rows.iter()
                        .find(|row| {
                            let k = row.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                            if allow {
                                k == "allow_once" || k == "allow_always"
                            } else {
                                k == "reject_once" || k == "reject_always"
                            }
                        })
                        .and_then(|row| row.get("optionId").and_then(|v| v.as_str()))
                        .map(str::to_owned)
                })
        };
        let option_id = match answer {
            Answer::Allow | Answer::AllowAlways => pick(true),
            Answer::Reject | Answer::RejectAlways | Answer::Cancel => pick(false),
        }
        .unwrap_or_else(|| {
            payload
                .get("options")
                .and_then(|v| v.as_array())
                .and_then(|rows| rows.first())
                .and_then(|row| row.get("optionId").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_owned()
        });
        let _ = cmds
            .send(SessionCommand::AnswerPermission {
                option_id,
                request_id: request_id.clone(),
            })
            .await;
    }
    // Remove the id once resolved so a stale id cannot be answered twice.
    pending_questions
        .lock()
        .expect("questions lock")
        .retain(|id| id != request_id);
}

/// Maps a `session/update` notification to UI events. Same semantics as
/// the stdio path: text chunks, tool-call lifecycle, usage.
async fn emit_client_event(events: &mpsc::Sender<ActorEvent>, msg: &serde_json::Value) {
    let update = &msg["params"]["update"];
    let kind = update.get("sessionUpdate").and_then(|v| v.as_str());
    let event = match kind {
        Some("agent_message_chunk") => update
            .pointer("/content/text")
            .and_then(|v| v.as_str())
            .map(|s| ClientEvent::Text(s.to_string())),
        Some("user_message_chunk") => update
            .pointer("/content/text")
            .and_then(|v| v.as_str())
            .map(|s| ClientEvent::UserText(s.to_string())),
        Some("tool_call") => update
            .get("title")
            .and_then(|v| v.as_str())
            .or_else(|| update.get("name").and_then(|v| v.as_str()).or(Some("tool")))
            .map(|title| ClientEvent::ToolCallStarted {
                title: title.to_string(),
            }),
        Some("usage_update") => Some(ClientEvent::Usage {
            used: update["used"].as_u64().unwrap_or(0),
            size: update["size"].as_u64().unwrap_or(0),
        }),
        _ => None,
    };
    if let Some(e) = event {
        let _ = events.send(ActorEvent::Client(e)).await;
    }
}
