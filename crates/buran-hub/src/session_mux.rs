//! Session multiplexer: one hub session fans its agent's `session/update`
//! stream out to every subscribed client, admits exactly one prompt per
//! session at a time, and resolves permission questions first-reply-wins.
//!
//! Muxing rules (Task 5 controller rulings):
//! - Prompt: a per-session `tokio::sync::Mutex`; a second concurrent
//!   prompt gets `MuxError::Busy` — no queueing.
//! - Permission: the question is broadcast to all subscribers, the first
//!   `_buran/permissionReply` wins and is the ONLY response forwarded to
//!   the agent; every other subscriber receives a
//!   `_buran/permissionResolved {request_id, choice}` notification (the
//!   casing matches `_buran/permissionRequest`'s `request_id` — final-fix
//!   M1), and any later reply for the same id is rejected with
//!   `MuxError::AlreadyResolved`.
//! - Envelope routing (final-fix B1): every hub→subscriber envelope is a
//!   `{method, params}` object carrying BOTH a `method` string and the
//!   original JSON-RPC `method` name under `acp_method`. The server's
//!   `serve_connection` filters on `method` (not the absence of it), so
//!   an agent's inbound ACP request (e.g. `session/request_permission`
//!   routed here from the hub's client-side handler) and a plain
//!   notification are unambiguous downstream.
//!
//! The mux talks to agents through the [`AgentLink`] trait (the surface
//! `agent::AgentProcess` exposes: prompt, permission request, take-once
//! update stream) so tests run against an in-process [`MockAgent`] with no
//! child processes; [`ProcessLink`] adapts a real spawned `AgentProcess`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicI64, Ordering};

use agent_client_protocol::v1::schema::{
    ContentBlock, PromptResponse, RequestPermissionRequest, SessionNotification,
};
use tokio::sync::{mpsc, oneshot};

/// Method name of the buran-specific resolved notification broadcast to
/// subscribers that did not win the permission race.
pub const PERMISSION_RESOLVED_METHOD: &str = "_buran/permissionResolved";

/// Identifies one subscribed client connection (its hub connection label).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClientRef(pub String);

impl ClientRef {
    fn key(&self) -> String {
        self.0.clone()
    }
}

/// One subscriber's stream of session updates (typed ACP envelopes:
/// agent `session/update` notifications plus `_buran/*` notifications).
pub type UpdateStream = mpsc::Receiver<AcpEnvelope>;

/// The mux's in-memory hub→subscriber envelope. Serialization at the
/// socket boundary (the per-connection forwarder in `server.rs`) produces
/// exactly the wire shape clients already speak:
/// `{method, params, acp_method}` → JSON-RPC `{jsonrpc, method, params}`,
/// so this typing is invisible on the wire.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AcpEnvelope {
    /// The named hub notification (`session/update`, `_buran/*`); also
    /// names the ACP method on the agent-request path (`acp_method` on
    /// the wire is redundant with this — see the module doc).
    pub method: String,
    pub params: MuxParams,
}

/// Payload of an [`AcpEnvelope`], typed per method. Untagged so the wire
/// form is the inner value verbatim (no variant wrapper); variant order
/// is load-bearing for deserialization — more specific shapes must come
/// before `PermissionRequest`, whose fields are all `#[serde(default)]`
/// and would otherwise swallow any object.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum MuxParams {
    /// The agent's `session/update` notification (sessionId already
    /// rewritten into the hub namespace by the link's pump).
    Update(SessionNotification),
    /// The `_buran/sessionUpdated` restored marker.
    SessionUpdated(SessionUpdatedParams),
    /// The `_buran/permissionResolved` marker (first-reply-wins closure).
    PermissionResolved(PermissionResolvedParams),
    /// The `_buran/permissionRequest` question.
    PermissionRequest(PermissionRequestParams),
    /// Anything else (test broadcasts, future notifications): passed
    /// through opaquely.
    Other(serde_json::Value),
}

/// Parameters of a permission question routed to subscribers.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PermissionRequestParams {
    /// Hub-wide permission request id (minted by [`SessionMux`], echoed
    /// by `_buran/permissionReply`; on the agent-originated path (B1) it
    /// also carries the agent's ACP request id so the winning reply can
    /// answer the right JSON-RPC request — an agent-minted id is NOT
    /// trusted for uniqueness (invariant M-2), only for correlation).
    #[serde(default)]
    pub request_id: i64,
    /// The agent's own JSON-RPC request id, when the question originated
    /// as an inbound agent request (`None` for hub-minted questions with
    /// no pending agent request to answer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_request_id: Option<i64>,
    /// Session the question belongs to.
    #[serde(default)]
    pub session_id: String,
    /// The agent's question payload, verbatim (the ACP
    /// `session/request_permission` request as the agent sent it).
    pub request: RequestPermissionRequest,
}

/// Parameters of the `_buran/sessionUpdated` marker broadcast on a
/// successful `session/load`. The wire key is the ACP-style camelCase
/// `sessionId`, matching `restored_marker`'s historical JSON.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SessionUpdatedParams {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub restored: bool,
}

/// Parameters of the `_buran/permissionResolved` marker (the snake_case
/// `request_id` matches `_buran/permissionRequest`'s key — final-fix M1;
/// the TUI/webui consumers read this form).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PermissionResolvedParams {
    pub request_id: i64,
    /// The winning outcome — or `{"error": ...}` when the answer
    /// round-trip to the agent failed (I-1). The outcome is the
    /// SUBSCRIBER dialect (`{optionId, kind}` / `{kind: "cancel"}`), not
    /// an ACP type, so it stays opaque here on purpose.
    pub choice: serde_json::Value,
}

/// The outcome chosen by the winning subscriber (the `_buran/permissionReply`
/// `outcome` value; subscriber dialect, intentionally opaque — see
/// [`PermissionResolvedParams::choice`]).
pub type PermissionResponse = serde_json::Value;

/// Errors the mux raises to callers.
#[derive(Debug, thiserror::Error)]
pub enum MuxError {
    #[error("session is busy with another turn")]
    Busy,
    #[error("permission request already resolved")]
    AlreadyResolved,
    #[error("no agent attached for session '{0}'")]
    UnknownSession(String),
    /// `session/load` on a session that is not Dead (already live or
    /// mid-turn): restoring is only meaningful after the agent exited.
    #[error("session '{0}' is already live")]
    AlreadyLive(String),
    #[error("agent error: {0}")]
    Agent(String),
}

/// Boxed future so the trait stays object-safe (`Arc<dyn AgentLink>`).
pub type BoxedAgentFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Spawns a fresh agent connection for one session id (the hub's
/// `session/load` resurrection path: a new `buran serve --resume <id>`
/// child whose fresh connection replays the transcript on load).
/// Production wires `crate::agent::spawn_process`; tests install doubles.
pub type SessionLoader =
    Arc<dyn Fn(String, LoadMode) -> BoxedAgentFuture<Result<(), String>> + Send + Sync>;

/// How a `session/load` attaches: plain resume of the stored transcript,
/// or a fork (copy-on-start — the loader spawns the child with
/// `--fork <source store id>` on a NEW hub session id; the dispatcher
/// returns that new id to the client as the load response's `sessionId`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadMode {
    Resume,
    /// Fork `source` (a hub id or transcript id, already resolved by the
    /// dispatcher's normal target resolution).
    Fork {
        source: String,
    },
}

/// The surface the mux needs from an agent connection. `agent::spawn_agent`
/// produces a [`ProcessLink`]; tests use [`MockAgent`].
pub trait AgentLink: Send + Sync + 'static {
    /// Run one turn; resolves with the stop reason when the agent
    /// finishes. Updates emitted during the turn flow through
    /// [`AgentLink::take_updates`], not here.
    fn prompt(
        &self,
        session_id: String,
        blocks: Vec<ContentBlock>,
    ) -> BoxedAgentFuture<Result<PromptResponse, String>>;

    /// Take the agent's update stream (once per agent connection).
    /// `None` when already taken.
    fn take_updates(&self) -> Option<mpsc::Receiver<SessionNotification>>;

    /// Ask the agent to abort its current turn (ACP `session/cancel`).
    fn cancel(&self, session_id: String) -> BoxedAgentFuture<Result<(), String>>;

    /// Forward an untyped session-scoped method (`session/set_mode`,
    /// `session/set_model`) to the agent connection verbatim. v1's
    /// ProcessLink maps back onto the typed SDK requests; the mock
    /// records the call.
    fn forward_method(
        &self,
        _method: &str,
        _params: &serde_json::Value,
    ) -> BoxedAgentFuture<Result<(), String>> {
        Box::pin(async { Err("forward_method not supported".into()) })
    }
}

/// Per-session mux state.
struct SessionCore {
    /// Held for the duration of a turn; `try_lock` failure means Busy.
    turn_lock: Arc<tokio::sync::Mutex<()>>,
    /// Turn-end generation, SENDER side (ADR 0019 subagents `wait`):
    /// bumped by the `prompt_turn` completion task AFTER the lock
    /// release + 300 ms straggler hold. Watchers
    /// (`turn_end_watcher`) subscribe before the in-flight check, so
    /// each bump lands only on watchers that armed during the turn.
    turn_ends_tx: tokio::sync::watch::Sender<u64>,
    subscribers: tokio::sync::Mutex<HashMap<String, mpsc::Sender<AcpEnvelope>>>,
    /// Pump-started guard: the update pump is spawned at most once per
    /// session (the agent's update stream is take-once).
    pump_started: tokio::sync::OnceCell<()>,
}

/// Drop guard for a prompt turn (invariant M-1 supervisor): if the caller
/// of [`SessionMux::prompt`] drops its future mid-turn (client disconnect,
/// hub-side timeout), the turn lock would silently release while the
/// agent keeps turning. This guard aborts the worker task and sends the
/// agent a `session/cancel` so the turn actually ends.
struct TurnGuard {
    agent: Arc<dyn AgentLink>,
    session_id: String,
    /// Abort handle for the worker running the agent turn; aborted on
    /// drop so the task cannot outlive the prompt future.
    worker: tokio::task::AbortHandle,
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        // A finished worker means a completed turn — no cancel needed.
        // (A still-running worker between `is_finished` and `abort` is
        // harmless: cancel then lands on an ending turn.)
        if self.worker.is_finished() {
            return;
        }
        self.worker.abort();
        let agent = Arc::clone(&self.agent);
        let session_id = self.session_id.clone();
        // Fire-and-forget: the dropping context must not block on the
        // agent's ack, but the cancel itself must be sent.
        tokio::spawn(async move {
            let _ = agent.cancel(session_id).await;
        });
    }
}

/// A pending permission question: the oneshot the winning reply resolves.
/// The original params ride the oneshot so `request_permission` forwards
/// exactly the broadcast question to the agent after the win — the
/// request id itself is the map key.
struct PendingPerm {
    /// The broadcast question, forwarded to the agent after the win.
    params: PermissionRequestParams,
    outcome_tx: oneshot::Sender<(serde_json::Value, PermissionRequestParams)>,
}

/// The session multiplexer. Cheap to clone; share across connection tasks.
#[derive(Clone)]
pub struct SessionMux {
    /// Agent used for sessions without a specific attachment.
    default_agent: Option<Arc<dyn AgentLink>>,
    /// Per-session agent overrides (spawned processes attach here).
    agents: Arc<tokio::sync::Mutex<HashMap<String, Arc<dyn AgentLink>>>>,
    sessions: Arc<tokio::sync::Mutex<HashMap<String, Arc<SessionCore>>>>,
    /// Pending permission questions, keyed by hub-wide request id
    /// (mux-level because `_buran/permissionReply` carries no session id).
    pending_perms: Arc<tokio::sync::Mutex<HashMap<i64, PendingPerm>>>,
    /// Take-once slot for the CALLER's post-win report (final-fix B1):
    /// whether answering the agent's JSON-RPC request succeeded. Consumed
    /// by `request_permission` after the win; `Some(Err(..))` turns the
    /// resolved marker into an error marker (I-1).
    pending_result: Arc<StdMutex<Option<Result<serde_json::Value, String>>>>,
    /// Monotonic source of hub-minted permission request ids (invariant
    /// M-2): the agent cannot be trusted to mint unique ids, and two
    /// concurrent questions must never collide.
    next_request_id: Arc<AtomicI64>,
    /// Resurrection seam for `session/load` (None = no restore support:
    /// every load errors). The real one spawns `buran serve --resume`.
    loader: Option<SessionLoader>,
    /// Every live subscriber connection, registered at connect (Task 13):
    /// socket clients that never created a session still want a stable
    /// [`ClientRef`] for `subscribe` (permission broadcasts and
    /// `session/load` markers address clients by ref, not by turn).
    clients: Arc<tokio::sync::Mutex<HashMap<String, ClientRef>>>,
    /// Per-connection all-sessions fan-in (final-fix M5): each live
    /// socket client gets ONE unbounded sink that every session's
    /// broadcast reaches. This replaces the old dual-path delivery
    /// (per-session `subscribe` channels + an all-sessions stream),
    /// which delivered every update twice to auto-subscribed clients.
    /// The per-connection forwarder task in `server.rs` owns the
    /// receiving end.
    all_streams: Arc<tokio::sync::Mutex<HashMap<String, mpsc::UnboundedSender<AcpEnvelope>>>>,
    /// Agent-death announcements (Task 13): the server mirrors Dead into
    /// the registry from this channel. Fired when a prompt turn on an
    /// attached agent fails (spawn workers see the ACP connection's
    /// transport error first).
    dead_tx: tokio::sync::broadcast::Sender<String>,
}

impl SessionMux {
    /// Mux whose sessions all talk to `agent` unless overridden by
    /// [`SessionMux::attach`].
    pub fn new(agent: impl AgentLink + 'static) -> Self {
        Self::with_default_arc(Arc::new(agent))
    }

    /// Same, with an already-erased link.
    pub fn with_default(agent: impl AgentLink + 'static) -> Self {
        Self::with_default_arc(Arc::new(agent))
    }

    /// Erased-link variant (tests hold `Arc<MockAgent>` handles).
    pub fn with_default_arc(agent: Arc<dyn AgentLink>) -> Self {
        Self {
            default_agent: Some(agent),
            agents: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            pending_perms: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            pending_result: Arc::new(StdMutex::new(None)),
            next_request_id: Arc::new(AtomicI64::new(1)),
            loader: None,
            clients: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            all_streams: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            dead_tx: tokio::sync::broadcast::channel(64).0,
        }
    }

    /// Mux with a resurrection loader for `session/load` (the hub wires
    /// `agent::spawn_process` here; tests inject recording doubles).
    pub fn new_with_loader(agent: Arc<dyn AgentLink>, loader: SessionLoader) -> Self {
        Self {
            loader: Some(loader),
            ..Self::with_default_arc(agent)
        }
    }

    /// Mint the next hub-wide permission request id (invariant M-2).
    pub fn mint_request_id(&self) -> i64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    /// The `ClientRef` for an already-connected client (Task 13): the
    /// server registers each connection label at `initialize`, so a
    /// subscriber that never created a session still has a stable mux
    /// identity for `subscribe`.
    pub async fn client(&self, label: &str) -> Option<ClientRef> {
        self.clients.lock().await.get(label).cloned()
    }

    /// Forward the agent's `session/cancel` (client-initiated abort) to
    /// the session's agent link.
    pub async fn cancel(&self, session_id: &str) -> Result<(), MuxError> {
        let agent = self
            .agent_for(session_id)
            .await
            .ok_or_else(|| MuxError::UnknownSession(session_id.to_string()))?;
        agent
            .cancel(session_id.to_string())
            .await
            .map_err(MuxError::Agent)
    }

    /// Mux with no default agent: sessions only become promptable once
    /// [`SessionMux::attach`] gives them an agent (the hub's state until
    /// Task 6 wires spawning).
    pub fn unattached() -> Self {
        Self {
            default_agent: None,
            ..Self::with_default_arc(Arc::new(NullAgent))
        }
        // `NullAgent` only satisfies the erased field type; `agent_for`
        // never returns it because `default_agent` is `None`.
    }

    /// Wire the resurrection loader onto an existing mux (the server
    /// builds the mux in `HubState::new` before the agent module's spawn
    /// closure exists; production calls this once at startup).
    pub fn set_loader(&mut self, loader: SessionLoader) {
        self.loader = Some(loader);
    }

    /// Method name of the hub-minted "session restored" marker broadcast
    /// to subscribers after a successful `session/load`.
    pub const SESSION_UPDATED_METHOD: &'static str = "_buran/sessionUpdated";

    /// The exact restored marker PARAMS broadcast on a successful load
    /// (the `{method, params}` envelope is assembled by `broadcast_to`;
    /// M5/TESTS: tests compare against this via `broadcast`'s `params`).
    pub fn restored_marker(session_id: &str) -> SessionUpdatedParams {
        SessionUpdatedParams {
            session_id: session_id.to_string(),
            restored: true,
        }
    }

    /// Resurrect a Dead session: spawn a fresh agent (which replays the
    /// stored transcript on load), re-attach current subscribers to its
    /// stream, and mark the session updated. Loading an already-live
    /// session is [`MuxError::AlreadyLive`].
    ///
    /// Concurrency: the `agents` map is checked under its lock (a live
    /// link means AlreadyLive), but the lock is NOT held across the
    /// spawn — the loader's own registry entry is per-session, and a
    /// concurrent second load on the same id would only double-spawn a
    /// resume child of the same transcript (ATIF appends stay consistent:
    /// the store serializes writers). Serialization of loads per session
    /// rides the PENDING_LINKS take-once slot plus the attach, which
    /// replaces the link idempotently.
    pub async fn load(&self, session_id: &str) -> Result<(), MuxError> {
        self.load_with_mode(session_id, LoadMode::Resume).await
    }

    /// `load` with an explicit mode (the fork path). The mux keys the
    /// session by the id the client sent; for [`LoadMode::Fork`] the
    /// loader spawns a child on a NEW hub session id — the mux key here
    /// IS that new id (the dispatcher mints it before calling), so the
    /// response just echoes `session_id`.
    pub async fn load_with_mode(&self, session_id: &str, mode: LoadMode) -> Result<(), MuxError> {
        let loader = self
            .loader
            .clone()
            .ok_or_else(|| MuxError::UnknownSession(session_id.to_string()))?;
        {
            let agents = self.agents.lock().await;
            if agents.contains_key(session_id) {
                return Err(MuxError::AlreadyLive(session_id.to_string()));
            }
        }
        // Registry-backed sessions never had a mux core until now; the
        // loader is the authority on whether the id exists at all (the
        // hub's loader reads the registry entry and fails on a miss).
        loader(session_id.to_string(), mode)
            .await
            .map_err(MuxError::Agent)?;
        // Spawn → attach: the new agent's update stream feeds the SAME
        // subscribers (subscription is mux-level, keyed by session id, so
        // re-attachment is just the attach itself). The loader hands the
        // fresh link back through `take_pending_agent` (it cannot reach
        // the mux it lives inside); an empty slot with a loader that
        // claims success is a wiring bug and surfaces as UnknownSession
        // on the next prompt rather than a silently dead session.
        if let Some(link) = crate::server::take_pending_agent(session_id) {
            self.attach(session_id, link).await;
        }
        let core = self.core(session_id).await;
        self.ensure_pump(session_id, &core).await;
        self.broadcast(
            session_id,
            Self::SESSION_UPDATED_METHOD,
            MuxParams::SessionUpdated(Self::restored_marker(session_id)),
        )
        .await;
        Ok(())
    }

    /// Attach a specific agent to one session (overrides the default).
    pub async fn attach(&self, session_id: &str, agent: Arc<dyn AgentLink>) {
        self.agents
            .lock()
            .await
            .insert(session_id.to_string(), agent);
    }

    async fn core(&self, session_id: &str) -> Arc<SessionCore> {
        let mut sessions = self.sessions.lock().await;
        sessions
            .entry(session_id.to_string())
            .or_insert_with(|| {
                let (turn_ends_tx, _) = tokio::sync::watch::channel(0u64);
                Arc::new(SessionCore {
                    turn_lock: Arc::new(tokio::sync::Mutex::new(())),
                    turn_ends_tx,
                    subscribers: tokio::sync::Mutex::new(HashMap::new()),
                    pump_started: tokio::sync::OnceCell::new(),
                })
            })
            .clone()
    }

    /// The agent link for a session (per-session override, else the
    /// default). `pub` for the server's `session/set_mode`/`set_model`
    /// forwarding.
    pub async fn agent_for(&self, session_id: &str) -> Option<Arc<dyn AgentLink>> {
        if let Some(agent) = self.agents.lock().await.get(session_id) {
            return Some(agent.clone());
        }
        self.default_agent.clone()
    }

    /// Spawn the broadcast pump for a session at most once. The
    /// `pump_started` cell is set ONLY after a pump actually spawns, so a
    /// subscribe that races ahead of `attach` (no agent yet) does not
    /// permanently poison the session's pump.
    ///
    /// INVARIANT (M-3, unresolved): with a single default agent and
    /// take-once update streams, only the first pumping session sees
    /// updates — per-session agents (each session spawning its own
    /// `AgentProcess`) is the fix; deferred to Task 7+ (see the report).
    async fn ensure_pump(&self, session_id: &str, core: &Arc<SessionCore>) {
        if core.pump_started.get().is_some() {
            return;
        }
        let Some(agent) = self.agent_for(session_id).await else {
            return;
        };
        let Some(mut updates) = agent.take_updates() else {
            return;
        };
        let mux = self.clone();
        let pump_core = Arc::clone(core);
        tokio::spawn(async move {
            while let Some(update) = updates.recv().await {
                mux.broadcast_to(&pump_core, "session/update", &MuxParams::Update(update))
                    .await;
            }
        });
        // Mark started only now: a concurrent racer that lost
        // `take_updates` returns without poisoning the cell.
        let _ = core.pump_started.set(());
    }

    /// Subscribe a client to a session's updates (final-fix M5): the
    /// registration keeps the session's fan-out alive (and pumps it), but
    /// delivery is single-path through `subscribe_updates`'s
    /// all-sessions sink — the returned stream is a bookkeeping handle
    /// the caller may drop. Tests that want the DIRECT per-session
    /// stream use [`SessionMux::subscribe_direct`].
    pub async fn subscribe(&self, session_id: &str, client: ClientRef) -> UpdateStream {
        self.subscribe_direct(session_id, client).await
    }

    /// The direct per-session stream (tests, and any future consumer
    /// that truly wants one session's fan-out only). NOT the socket
    /// clients' delivery path (M5: that is `subscribe_updates` alone).
    pub async fn subscribe_direct(&self, session_id: &str, client: ClientRef) -> UpdateStream {
        let core = self.core(session_id).await;
        let (tx, rx) = mpsc::channel(256);
        core.subscribers.lock().await.insert(client.key(), tx);
        self.ensure_pump(session_id, &core).await;
        rx
    }

    /// Register a live client connection under its server-assigned label
    /// (Task 13). Called once per connection at `initialize`, before any
    /// `subscribe`; the label→ref map gives `MuxError`-free lookups for
    /// clients that only attach to existing sessions.
    pub async fn register_client(&self, label: &str) -> ClientRef {
        let client = ClientRef(label.to_string());
        self.clients
            .lock()
            .await
            .insert(label.to_string(), client.clone());
        client
    }

    /// Drop a client's registration (connection closed). Session
    /// subscriptions are NOT removed here — a ref never re-subscribes
    /// (one subscribe per connection), and a stale subscriber entry with
    /// a dead channel is dropped by the next `broadcast_to` fan-out.
    pub async fn unregister_client(&self, label: &str) {
        self.clients.lock().await.remove(label);
        self.all_streams.lock().await.remove(label);
        // Per-session subscriber entries for this label stay behind as
        // stale bounded channels; the next `broadcast_to` fan-out drops
        // the closed ones.
    }

    /// Subscribe to agent-death announcements (session ids). The server
    /// mirrors these into the registry as Dead entries.
    pub fn dead_sessions(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.dead_tx.subscribe()
    }

    /// The death-announcement SENDER, for links that observe their
    /// child's transport termination directly (ProcessLink's watcher):
    /// death without a prompt must still flip the registry to Dead and
    /// free the session for `session/load`.
    pub fn death_sender(&self) -> tokio::sync::broadcast::Sender<String> {
        self.dead_tx.clone()
    }

    /// Drop a session's agent link (after a death announcement): the
    /// session becomes loadable again — the resurrection path requires
    /// no live link in the `agents` map.
    pub async fn detach_agent(&self, session_id: &str) {
        self.agents.lock().await.remove(session_id);
    }

    /// Announce an agent death for a session (liveness mirror).
    fn announce_dead(&self, session_id: &str) {
        let _ = self.dead_tx.send(session_id.to_string());
    }

    /// The all-sessions update stream for one registered client (Task
    /// 13; final-fix M5: the SOLE delivery path — every session's
    /// broadcast lands here, so the per-connection forwarder drains this
    /// and per-session `subscribe` returns only a bookkeeping handle).
    /// `None` when the label was never registered (a connection that
    /// skipped `initialize` gets no live stream — dispatch never
    /// subscribes a ghost).
    pub async fn subscribe_updates(
        &self,
        client: &ClientRef,
    ) -> Option<mpsc::UnboundedReceiver<AcpEnvelope>> {
        let clients = self.clients.lock().await;
        if !clients.contains_key(&client.0) {
            return None;
        }
        drop(clients);
        let (tx, rx) = mpsc::unbounded_channel();
        self.all_streams.lock().await.insert(client.0.clone(), tx);
        Some(rx)
    }

    /// Run one turn with streaming: the returned oneshot carries the
    /// turn's REAL outcome (`PromptResponse` or error text) when the
    /// turn finishes. The caller parks its JSON-RPC response on it —
    /// safe since the connection's detached-dispatch refactor (the
    /// dispatch task waits here while the connection keeps reading and
    /// forwarding updates; the reply re-enters the same writer funnel
    /// as the streamed chunks, so ordering holds by construction).
    /// Chunks stream to subscribers through the session's pump while
    /// the turn runs; a concurrent second prompt gets [`MuxError::Busy`]
    /// (the turn lock moves into the detached completion task and is
    /// released only when the turn ends). The completion task also owns
    /// the [`TurnGuard`], so a hub shutdown mid-turn still cancels the
    /// agent. A failed turn on a per-session agent announces death so
    /// the server's liveness mirror flips the registry entry to Dead.
    pub async fn prompt_turn(
        &self,
        session_id: &str,
        blocks: Vec<ContentBlock>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<PromptResponse, String>>, MuxError> {
        let core = self.core(session_id).await;
        // Owned guard over the session's turn lock (`OwnedMutexGuard`):
        // `try_lock_owned` consumes an owning Arc of the mutex, so take
        // the mutex Arc out of the SessionCore clone — the guard then
        // moves into the detached completion task and holds the lock for
        // the WHOLE turn even though this request resolves now.
        let turn = Arc::clone(&core.turn_lock)
            .try_lock_owned()
            .map_err(|_| MuxError::Busy)?;
        self.ensure_pump(session_id, &core).await;
        let agent = self
            .agent_for(session_id)
            .await
            .ok_or_else(|| MuxError::UnknownSession(session_id.to_string()))?;
        let worker = {
            let agent = Arc::clone(&agent);
            let sid = session_id.to_string();
            tokio::spawn(async move { agent.prompt(sid, blocks).await })
        };
        let guard = TurnGuard {
            agent: Arc::clone(&agent),
            session_id: session_id.to_string(),
            worker: worker.abort_handle(),
        };
        // Detach the completion: the worker keeps turning under the
        // guard's supervision; the turn lock and guard both move into
        // this task and are released when the turn ends (a hub shutdown
        // that drops this task aborts the worker and cancels the agent —
        // the same supervisor contract `prompt` has).
        let mux = self.clone();
        let attached = self.is_attached(session_id).await;
        let sid = session_id.to_string();
        // The completion task bumps this AFTER the lock release + 300 ms
        // hold (the `wait` marker — see `turn_end_watcher`). Cloned
        // from the core so the channel lives exactly as long as the
        // session does.
        let turn_ends = core.turn_ends_tx.clone();
        let (outcome_tx, outcome_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let outcome = worker.await;
            drop(guard);
            drop(turn);
            drop(agent);
            let report = match outcome {
                Ok(Ok(response)) => Ok(response),
                Ok(Err(error)) => Err(error),
                Err(join_error) => {
                    // Mirror `prompt`'s join handling: a cancelled worker
                    // (the caller dropped out) or a panic reports as an
                    // agent error either way.
                    Err(if join_error.is_cancelled() {
                        "turn aborted".to_string()
                    } else {
                        format!("turn panicked: {join_error}")
                    })
                }
            };
            // Hold briefly before resolving the parked response: the
            // turn's final chunk notifications travel a different
            // connection than the prompt RESPONSE (the agent's SSE
            // update stream vs the POST body), so the hub's funnels can
            // reorder them at the source — without the hold, the tail
            // chunks could still be in flight when the response enters
            // the writer queue ahead of them (observed same-millisecond
            // race, Dec 2026). One funnel alone cannot fix an upstream
            // reorder; this hold can. Genuinely slow stragglers past
            // 300 ms still arrive after the marker (the UI keeps
            // appending regardless).
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let failed = report.is_err();
            // First send wins; the caller may have dropped the receiver
            // (client disconnected mid-turn), which is fine.
            let _ = outcome_tx.send(report);
            // The wait marker (see `turn_end_watcher`): every watcher
            // that armed during this turn is released here — AFTER the
            // lock drop and the straggler hold, so `wait`'s tail-chunk
            // drain covers the turn's final chunks.
            turn_ends.send_modify(|generation| *generation += 1);
            if attached && failed {
                mux.announce_dead(&sid);
            }
        });
        Ok(outcome_rx)
    }

    /// Whether this session has a specifically attached agent (vs a
    /// shared default): death announcements only make sense per-session.
    async fn is_attached(&self, session_id: &str) -> bool {
        self.agents.lock().await.contains_key(session_id)
    }

    /// Start the session's update pump without a prompt (Task 13): a
    /// freshly attached agent's notifications (replays on load, command
    /// announcements) must flow to subscribers before any turn runs.
    pub async fn ensure_session_pump(&self, session_id: &str) {
        let core = self.core(session_id).await;
        self.ensure_pump(session_id, &core).await;
    }

    /// Watcher for the CURRENT turn's end (ADR 0019 subagents `wait`).
    /// Each `prompt_turn` completion bumps a per-session generation
    /// counter (the `turn_ends` watch channel) AFTER the 300 ms
    /// straggler hold and the lock release, so `changed()` on the
    /// returned receiver IS the turn-end marker — no new broadcast, no
    /// wire change. Subscribing happens BEFORE the in-flight check so a
    /// turn that ends between the two steps cannot be missed.
    ///
    /// Returns `(watcher, turn_in_flight)`: `turn_in_flight` is the
    /// turn lock's instantaneous state — `false` means no turn is
    /// running, so there is nothing to wait on (the caller errors
    /// honestly; a finished turn's outcome lives in the transcript
    /// once the registry flips the entry Dead).
    ///
    /// `None` when the session has no mux core at all (never attached,
    /// never prompted).
    pub async fn turn_end_watcher(
        &self,
        session_id: &str,
    ) -> Option<(tokio::sync::watch::Receiver<u64>, bool)> {
        let sessions = self.sessions.lock().await;
        let core = sessions.get(session_id)?.clone();
        drop(sessions);
        // Subscribe first: a fresh receiver marks the CURRENT generation
        // as seen, so it fires only on the NEXT bump — never on a
        // release that already happened.
        let watcher = core.turn_ends_tx.subscribe();
        let turn_in_flight = core.turn_lock.try_lock().is_err();
        Some((watcher, turn_in_flight))
    }

    /// Run one turn. A concurrent turn in flight makes this return
    /// [`MuxError::Busy`] immediately — there is no queue.
    pub async fn prompt(
        &self,
        session_id: &str,
        blocks: Vec<ContentBlock>,
    ) -> Result<PromptResponse, MuxError> {
        let core = self.core(session_id).await;
        let _turn = core.turn_lock.try_lock().map_err(|_| MuxError::Busy)?;
        self.ensure_pump(session_id, &core).await;
        let agent = self
            .agent_for(session_id)
            .await
            .ok_or_else(|| MuxError::UnknownSession(session_id.to_string()))?;

        // Supervisor (invariant M-1): the agent turn runs in a worker task
        // so a drop of THIS future mid-turn (client disconnect) aborts the
        // worker and cancels the agent's turn via the TurnGuard instead of
        // leaving the agent running with the lock silently released.
        let worker = {
            let agent = Arc::clone(&agent);
            let sid = session_id.to_string();
            tokio::spawn(async move { agent.prompt(sid, blocks).await })
        };
        let guard = TurnGuard {
            agent: Arc::clone(&agent),
            session_id: session_id.to_string(),
            worker: worker.abort_handle(),
        };
        // Wait for the worker; the guard stays alive for the whole await,
        // so a drop of THIS future aborts the worker + cancels the agent.
        let joined = worker.await;
        drop(guard);
        drop(agent);
        joined
            .unwrap_or_else(|join_error| {
                // Worker cancelled (this future was dropped) or panicked:
                // report as an agent error either way.
                Err(if join_error.is_cancelled() {
                    "turn aborted".to_string()
                } else {
                    format!("turn panicked: {join_error}")
                })
            })
            .map_err(MuxError::Agent)
    }

    /// Route an AGENT-originated permission question (the B1 seam): the
    /// hub's ACP client handler captured the agent's inbound
    /// `session/request_permission` with its wire request id, and this
    /// entry point broadcasts it to subscribers keeping BOTH ids — the
    /// hub-minted id is the `_buran/permissionReply` correlation key
    /// (invariant M-2), the agent's id rides along so the winning reply
    /// can answer the right JSON-RPC request. Returns the winning outcome
    /// plus the agent's request id.
    pub async fn agent_request_permission(
        &self,
        session_id: &str,
        request: RequestPermissionRequest,
        agent_request_id: i64,
    ) -> Result<(PermissionResponse, i64), MuxError> {
        let params = PermissionRequestParams {
            request_id: 0, // re-minted by `request_permission` (M-2).
            agent_request_id: Some(agent_request_id),
            session_id: session_id.to_string(),
            request,
        };
        let outcome = self.request_permission(session_id, params).await?;
        Ok((outcome, agent_request_id))
    }

    /// Broadcast a permission question to all subscribers and await the
    /// first `_buran/permissionReply`. The winner's outcome is the only
    /// response the agent sees; ALL subscribers (winners and losers) then
    /// receive a `_buran/permissionResolved` notification — including on
    /// agent-forward failure, so no subscriber keeps a forever-unanswerable
    /// prompt (I-1).
    ///
    /// Invariant M-2: the hub mints the permission request id (any id the
    /// caller supplied is overwritten), so concurrent questions never
    /// collide regardless of what the agent sent. An `agent_request_id`
    /// (B1 path) is preserved untouched.
    pub async fn request_permission(
        &self,
        session_id: &str,
        mut params: PermissionRequestParams,
    ) -> Result<PermissionResponse, MuxError> {
        params.session_id = session_id.to_string();
        // Invariant M-2: the hub mints permission request ids — any id the
        // caller supplied is overwritten unconditionally (there is no
        // pre-fill path), so concurrent questions can never collide. The
        // agent's own request id (B1) is correlation-only and survives.
        params.request_id = self.mint_request_id();
        let core = self.core(session_id).await;
        let (outcome_tx, outcome_rx) = oneshot::channel();
        self.pending_perms.lock().await.insert(
            params.request_id,
            PendingPerm {
                params: params.clone(),
                outcome_tx,
            },
        );
        self.broadcast_to(
            &core,
            "_buran/permissionRequest",
            &MuxParams::PermissionRequest(params.clone()),
        )
        .await;

        // First reply wins (the map removal in `permission_reply` is the
        // atomic decision point). The params ride the oneshot so the
        // CALLER (agent.rs's inbound-request handler) can answer the
        // agent's JSON-RPC request — there is no hub→agent forward step
        // anymore (final-fix B1: in ACP the request flows agent→client,
        // and this return value IS the client's answer).
        let (outcome, _forwarded_params) =
            outcome_rx.await.map_err(|_| MuxError::AlreadyResolved)?;

        // Nothing can fail between the win and the return anymore (no
        // agent forward), but on ANY exit path subscribers must still
        // learn the question is settled — including the error marker
        // when the CALLER reports a failed answer round-trip.
        let settled = self.pending_result.lock().unwrap().take();
        let settled_choice = match &settled {
            Some(Err(error)) => serde_json::json!({ "error": error }),
            _ => outcome.clone(),
        };
        self.broadcast_to(
            &core,
            PERMISSION_RESOLVED_METHOD,
            // M1: snake_case `request_id`, matching
            // `_buran/permissionRequest` (and the webui/TUI consumers,
            // which both read the snake_case form).
            &MuxParams::PermissionResolved(PermissionResolvedParams {
                request_id: params.request_id,
                choice: settled_choice,
            }),
        )
        .await;

        match settled {
            Some(Err(error)) => Err(MuxError::Agent(error)),
            _ => Ok(outcome),
        }
    }

    /// Record the outcome of answering the agent's JSON-RPC request for
    /// the in-flight `request_permission` (final-fix B1): the caller
    /// (agent.rs) resolves the pending question through
    /// `permission_reply`, then reports whether the answer actually
    /// reached the agent. A failure here converts the broadcast's
    /// resolved marker into an error marker so subscribers dismiss a
    /// question the agent never saw answered (I-1).
    pub fn settle_with(&self, result: Result<(), String>) {
        *self.pending_result.lock().unwrap() = Some(result.map(|_| serde_json::Value::Null));
    }

    /// A subscriber's answer to a broadcast permission question. The first
    /// reply for a request id wins; later ones are rejected.
    pub async fn permission_reply(
        &self,
        request_id: i64,
        outcome: serde_json::Value,
    ) -> Result<(), MuxError> {
        let pending = self
            .pending_perms
            .lock()
            .await
            .remove(&request_id)
            .ok_or(MuxError::AlreadyResolved)?;
        // A send only fails when `request_permission` was dropped outright
        // (hub shutdown); removing the entry already closed the race.
        let _ = pending.outcome_tx.send((outcome, pending.params));
        Ok(())
    }

    /// Push a named notification to every subscriber of a session
    /// (final-fix B1: also the inbound-agent-request routing seam — the
    /// server's client-side ACP handlers fan hub-routed questions out
    /// through here).
    pub async fn broadcast(&self, session_id: &str, method: &str, params: MuxParams) {
        let core = self.core(session_id).await;
        self.broadcast_to(&core, method, &params).await;
    }

    /// Fan `update` out as a NAMED envelope to every subscriber of a
    /// session (final-fix M5: this is the ONLY delivery path — the old
    /// duplicate all-sessions fan-out in `broadcast_to` is gone, and the
    /// per-connection forwarder task now drains `subscribe`'s stream for
    /// the sessions it registered).
    ///
    /// Envelope shape: `{method, params, acp_method}`. `method` is the
    /// named hub notification (`_buran/*` for mux-emitted markers and
    /// permission traffic, `session/update` for agent notifications);
    /// `acp_method` carries the original JSON-RPC method name so the
    /// server's per-connection reader can distinguish an agent's inbound
    /// ACP REQUEST (B1 routing) from a subscriber-side notification on
    /// the same wire.
    async fn broadcast_to(&self, core: &SessionCore, method: &str, params: &MuxParams) {
        let envelope = AcpEnvelope {
            // Redundant with `method` on the wire for hub-emitted
            // notifications, but load-bearing on the agent-request path:
            // it names the ACP method the payload answers/asks.
            method: method.to_string(),
            params: params.clone(),
        };
        let mut subscribers = core.subscribers.lock().await;
        subscribers.retain(|_, tx| !tx.is_closed());
        for tx in subscribers.values() {
            // Backpressure semantics (M-1): a FULL bounded subscriber
            // channel skips THIS update but keeps the subscription; a
            // CLOSED channel is removed. `try_send` never stalls the pump.
            let _ = tx.try_send(envelope.clone());
        }
        drop(subscribers);
        // M5 single delivery path: the per-connection all-sessions sink.
        // Every envelope reaches each live socket connection exactly once
        // — through THIS map. Unbounded sends never stall the pump; a
        // closed sink is a disconnected client and is removed.
        let mut streams = self.all_streams.lock().await;
        streams.retain(|_, tx| !tx.is_closed());
        tracing::debug!(method = %method, sinks = streams.len(), "broadcast_to all_streams fan-out");
        for tx in streams.values() {
            let _ = tx.send(envelope.clone());
        }
    }
}

/// Placeholder link for [`SessionMux::unattached`]; never consulted because
/// that constructor leaves `default_agent` as `None`.
struct NullAgent;

impl AgentLink for NullAgent {
    fn prompt(
        &self,
        _session_id: String,
        _blocks: Vec<ContentBlock>,
    ) -> BoxedAgentFuture<Result<PromptResponse, String>> {
        Box::pin(async { Err("no agent".into()) })
    }

    fn take_updates(&self) -> Option<mpsc::Receiver<SessionNotification>> {
        None
    }

    fn cancel(&self, _session_id: String) -> BoxedAgentFuture<Result<(), String>> {
        Box::pin(async { Err("no agent".into()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        ContentChunk, SessionId, SessionUpdate, StopReason, TextContent, ToolCallId,
        ToolCallUpdate, ToolCallUpdateFields,
    };
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    /// In-process agent double: `prompt` emits three chunk updates then a
    /// stop reason (with a small delay so the busy-prompt race is
    /// observable), permission outcomes are recorded for assertions.
    struct MockAgent {
        updates_tx: mpsc::Sender<SessionNotification>,
        updates_rx: StdMutex<Option<mpsc::Receiver<SessionNotification>>>,
        turn_delay: Duration,
        /// Cancel flag: `prompt` polls it to end its turn early. Arc'd so
        /// the prompt future can own a handle across awaits.
        cancelled: Arc<StdMutex<bool>>,
    }

    impl MockAgent {
        fn new() -> Self {
            let (tx, rx) = mpsc::channel(64);
            Self {
                updates_tx: tx,
                updates_rx: StdMutex::new(Some(rx)),
                cancelled: Arc::new(StdMutex::new(false)),
                turn_delay: Duration::from_millis(50),
            }
        }
    }

    impl AgentLink for MockAgent {
        fn prompt(
            &self,
            _session_id: String,
            _blocks: Vec<ContentBlock>,
        ) -> BoxedAgentFuture<Result<PromptResponse, String>> {
            let tx = self.updates_tx.clone();
            let delay = self.turn_delay;
            // The flag lives behind an Arc so the prompt future can own a
            // handle across awaits; `cancel` sets it and each poll point
            // in the turn checks it.
            let cancelled = Arc::clone(&self.cancelled);
            Box::pin(async move {
                for i in 1..=3 {
                    if *cancelled.lock().unwrap() {
                        return Ok(PromptResponse::new(StopReason::Cancelled));
                    }
                    let _ = tx
                        .send(SessionNotification::new(
                            SessionId::new("mock-session"),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new(format!("chunk {i}"))),
                            )),
                        ))
                        .await;
                }
                tokio::time::sleep(delay).await;
                // A cancel that lands during the delay ends the turn early.
                if *cancelled.lock().unwrap() {
                    return Ok(PromptResponse::new(StopReason::Cancelled));
                }
                Ok(PromptResponse::new(StopReason::EndTurn))
            })
        }

        fn take_updates(&self) -> Option<mpsc::Receiver<SessionNotification>> {
            self.updates_rx.lock().unwrap().take()
        }

        fn cancel(&self, _session_id: String) -> BoxedAgentFuture<Result<(), String>> {
            *self.cancelled.lock().unwrap() = true;
            Box::pin(async { Ok(()) })
        }
    }

    fn client_ref(name: &str) -> ClientRef {
        ClientRef(name.to_string())
    }

    /// Agent double for load tests: records the ids it was asked to
    /// resurrect; a real spawner would attach the fresh process as the
    /// session's agent, which the injected loader closure does here.
    struct LoadAgent {
        loaded: StdMutex<Vec<String>>,
    }

    impl LoadAgent {
        fn new() -> Self {
            Self {
                loaded: StdMutex::new(Vec::new()),
            }
        }

        fn loaded(&self) -> Vec<String> {
            self.loaded.lock().unwrap().clone()
        }
    }

    impl AgentLink for LoadAgent {
        fn prompt(
            &self,
            _session_id: String,
            _blocks: Vec<ContentBlock>,
        ) -> BoxedAgentFuture<Result<PromptResponse, String>> {
            Box::pin(async { Err("unused".into()) })
        }

        fn take_updates(&self) -> Option<mpsc::Receiver<SessionNotification>> {
            None
        }

        fn cancel(&self, _session_id: String) -> BoxedAgentFuture<Result<(), String>> {
            Box::pin(async { Err("unused".into()) })
        }
    }

    /// The loader double: records the id (the resurrection assertion).
    fn loader_of(agent: Arc<LoadAgent>) -> SessionLoader {
        Arc::new(
            move |session_id: String, _mode: crate::session_mux::LoadMode| {
                agent.loaded.lock().unwrap().push(session_id.clone());
                Box::pin(async move { Ok(()) })
            },
        )
    }
    fn text_block(text: &str) -> ContentBlock {
        ContentBlock::Text(TextContent::new(text))
    }

    fn params(request_id: i64) -> PermissionRequestParams {
        PermissionRequestParams {
            request_id,
            agent_request_id: None,
            session_id: "s1".into(),
            request: RequestPermissionRequest::new(
                SessionId::new("s1"),
                ToolCallUpdate::new(ToolCallId::new("tc1"), ToolCallUpdateFields::default()),
                Vec::new(),
            ),
        }
    }

    fn allow_once() -> serde_json::Value {
        serde_json::json!({ "optionId": "allow_once", "kind": "allow_once" })
    }

    fn deny() -> serde_json::Value {
        serde_json::json!({ "optionId": "reject", "kind": "reject_once" })
    }

    /// Drain exactly `n` updates with a timeout (test failure, not hang).
    async fn collect(stream: &mut UpdateStream, n: usize) -> Vec<AcpEnvelope> {
        let mut updates = Vec::new();
        for _ in 0..n {
            let update = tokio::time::timeout(Duration::from_secs(2), stream.recv())
                .await
                .expect("timed out waiting for update")
                .expect("update stream closed early");
            updates.push(update);
        }
        updates
    }

    /// Wait until a `_buran/permissionResolved` marker for `request_id`
    /// arrives; returns the marker.
    async fn wait_for_resolved(
        stream: &mut UpdateStream,
        request_id: i64,
    ) -> PermissionResolvedParams {
        loop {
            let update = tokio::time::timeout(Duration::from_secs(2), stream.recv())
                .await
                .expect("timed out waiting for permissionResolved")
                .expect("update stream closed early");
            if update.method == PERMISSION_RESOLVED_METHOD
                && let MuxParams::PermissionResolved(marker) = update.params
                && marker.request_id == request_id
            {
                return marker;
            }
        }
    }

    /// Read the hub-minted request id off the broadcast question
    /// (`_buran/permissionRequest`). Tests no longer pick ids: the hub does.
    async fn minted_request_id(stream: &mut UpdateStream) -> i64 {
        loop {
            let update = tokio::time::timeout(Duration::from_secs(2), stream.recv())
                .await
                .expect("timed out waiting for permissionRequest")
                .expect("update stream closed early");
            if update.method == "_buran/permissionRequest"
                && let MuxParams::PermissionRequest(question) = update.params
            {
                return question.request_id;
            }
        }
    }

    #[tokio::test]
    async fn updates_reach_both_subscribers() {
        let mux = Arc::new(SessionMux::new(MockAgent::new()));
        let mut s1 = mux.subscribe("s1", client_ref("c1")).await;
        let mut s2 = mux.subscribe("s1", client_ref("c2")).await;
        mux.prompt("s1", vec![text_block("hello")]).await.unwrap();
        let u1 = collect(&mut s1, 3).await;
        let u2 = collect(&mut s2, 3).await;
        assert_eq!(u1, u2);
        assert_eq!(
            u1[0].params,
            MuxParams::Update(SessionNotification::new(
                SessionId::new("mock-session"),
                SessionUpdate::AgentMessageChunk(ContentChunk::new(text_block("chunk 1"))),
            ))
        );
    }

    #[tokio::test]
    async fn prompt_while_turning_is_busy() {
        let mux = SessionMux::new(MockAgent::new());
        let mux = Arc::new(mux);
        let turn = {
            let mux = mux.clone();
            tokio::spawn(async move { mux.prompt("s1", vec![text_block("go")]).await })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        let err = mux
            .prompt("s1", vec![text_block("again")])
            .await
            .unwrap_err();
        assert!(matches!(err, MuxError::Busy));
        turn.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn resolves_second_answer_to_permission_resolved_only() {
        let mock = Arc::new(MockAgent::new());
        let mux = Arc::new(SessionMux::with_default_arc(mock.clone()));
        let _s1 = mux.subscribe("s1", client_ref("c1")).await;
        let mut s2 = mux.subscribe("s1", client_ref("c2")).await;

        let request = {
            let mux = mux.clone();
            tokio::spawn(async move { mux.request_permission("s1", params(0)).await })
        };
        // Let the broadcast land, then read the hub-minted id (M-2: tests
        // never choose permission ids themselves).
        let id = minted_request_id(&mut s2).await;

        // First reply wins.
        mux.permission_reply(id, allow_once()).await.unwrap();
        let outcome = request.await.unwrap().unwrap();
        assert_eq!(outcome, allow_once());

        // B1: the mock no longer records a "forward to agent" step — the
        // winning outcome IS the return value (agent.rs answers the
        // agent's JSON-RPC request with it), asserted above.

        // The other subscriber is told the question is settled.
        let resolved = wait_for_resolved(&mut s2, id).await;
        assert_eq!(resolved.choice, allow_once());

        // A late reply for the same id is rejected.
        let err = mux.permission_reply(id, deny()).await.unwrap_err();
        assert!(matches!(err, MuxError::AlreadyResolved));
    }

    #[tokio::test]
    async fn forward_failure_still_broadcasts_resolved_marker() {
        // Final-fix B1: the caller (agent.rs's inbound-request handler)
        // reports a failed answer round-trip through `settle_with`; the
        // subscribers must still see the question settled - with an error
        // marker instead of a choice (no forever-pending prompt, I-1).
        let mux = Arc::new(SessionMux::new(MockAgent::new()));
        let mut s1 = mux.subscribe("s1", client_ref("c1")).await;

        let request = {
            let mux = mux.clone();
            tokio::spawn(async move { mux.request_permission("s1", params(0)).await })
        };
        let id = minted_request_id(&mut s1).await;
        mux.permission_reply(id, allow_once()).await.unwrap();
        // The agent's JSON-RPC request was dropped (connection died): the
        // caller records the failure before awaiting the result.
        mux.settle_with(Err("agent connection closed".into()));

        // The caller sees the failure...
        assert!(request.await.unwrap().is_err());

        // ...but the subscriber still learns the question is settled, with
        // an error marker instead of a choice — no forever-pending prompt.
        let resolved = wait_for_resolved(&mut s1, id).await;
        assert!(
            resolved.choice.get("error").is_some(),
            "expected error marker, got {resolved:?}"
        );
    }

    #[tokio::test]
    async fn subscribe_before_attach_pumps_after_attach() {
        // I-2 regression: subscribing before any agent exists must not
        // poison the session's pump — after attach, updates flow.
        let mux = Arc::new(SessionMux::unattached());
        let mut s1 = mux.subscribe("s1", client_ref("c1")).await;
        mux.attach("s1", Arc::new(MockAgent::new())).await;
        mux.prompt("s1", vec![text_block("late attach")])
            .await
            .unwrap();
        let updates = collect(&mut s1, 3).await;
        assert_eq!(
            updates[0].params,
            MuxParams::Update(SessionNotification::new(
                SessionId::new("mock-session"),
                SessionUpdate::AgentMessageChunk(ContentChunk::new(text_block("chunk 1"))),
            ))
        );
    }

    #[tokio::test]
    async fn cancel_terminates_the_turn_early() {
        let mock = Arc::new(MockAgent::new());
        let mux = Arc::new(SessionMux::with_default_arc(mock.clone()));
        let _s = mux.subscribe("s1", client_ref("c1")).await;
        let turn = {
            let mux = mux.clone();
            tokio::spawn(async move { mux.prompt("s1", vec![text_block("long")]).await })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        mux.agent_for("s1")
            .await
            .unwrap()
            .cancel("s1".into())
            .await
            .unwrap();
        let result = turn.await.unwrap().unwrap();
        assert_eq!(result.stop_reason, StopReason::Cancelled);
    }

    #[tokio::test]
    async fn prompt_without_agent_is_unknown_session() {
        let mux = SessionMux::unattached();
        let err = mux.prompt("s1", vec![text_block("go")]).await.unwrap_err();
        assert!(matches!(err, MuxError::UnknownSession(_)));
    }

    #[tokio::test]
    async fn broadcast_reaches_subscribers_of_that_session_only() {
        let mux = SessionMux::unattached();
        let mut s1 = mux.subscribe_direct("a", client_ref("c1")).await;
        let mut s2 = mux.subscribe_direct("b", client_ref("c2")).await;
        mux.broadcast(
            "a",
            "_buran/testNote",
            MuxParams::Other(serde_json::json!({ "note": 1 })),
        )
        .await;
        let got = tokio::time::timeout(Duration::from_millis(200), s1.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.method, "_buran/testNote");
        assert_eq!(
            got.params,
            MuxParams::Other(serde_json::json!({ "note": 1 }))
        );
        // Session b heard nothing.
        let quiet = tokio::time::timeout(Duration::from_millis(50), s2.recv()).await;
        assert!(quiet.is_err());
    }

    /// Load a session marked Dead: a fresh agent spawns, the hub session
    /// id is REUSED (subscribers keep their subscription), and every
    /// current subscriber sees a `_buran/sessionUpdated` marker.
    /// (Pinned test name per the Task 9 brief: `load_resurrects_dead_session`.)
    #[tokio::test]
    async fn load_resurrects_dead_session() {
        let mock = Arc::new(LoadAgent::new());
        let loader = loader_of(mock.clone());
        let mux = Arc::new(SessionMux::new_with_loader(mock.clone(), loader));
        let mut s1 = mux.subscribe("s1", client_ref("c1")).await;
        let mut s2 = mux.subscribe("s1", client_ref("c2")).await;

        mux.load("s1").await.expect("load succeeds");
        assert_eq!(mock.loaded(), ["s1"]);

        // Both subscribers get the restored marker (M5: `subscribe`'s
        // stream is the direct fan-out; the envelope is named).
        let u1 = collect(&mut s1, 1).await;
        let u2 = collect(&mut s2, 1).await;
        for (u, name) in [(u1[0].clone(), "c1"), (u2[0].clone(), "c2")] {
            assert_eq!(
                u.method,
                SessionMux::SESSION_UPDATED_METHOD,
                "{name} saw {u:?}"
            );
            assert_eq!(
                u.params,
                MuxParams::SessionUpdated(SessionMux::restored_marker("s1")),
                "{name} saw {u:?}"
            );
        }

        // Loading again: the new agent is attached, so the session is live.
        mux.attach("s1", Arc::new(MockAgent::new())).await;
        let err = mux.load("s1").await.unwrap_err();
        assert!(matches!(err, MuxError::AlreadyLive(_)));
    }

    #[tokio::test]
    async fn load_unknown_session_errors() {
        let mux = SessionMux::unattached();
        let err = mux.load("nope").await.unwrap_err();
        assert!(matches!(err, MuxError::UnknownSession(_)));
    }

    /// Invariant M-2: two concurrent permission questions get distinct
    /// hub-minted request ids.
    #[tokio::test]
    async fn concurrent_permission_requests_get_distinct_hub_ids() {
        let mux = Arc::new(SessionMux::new(MockAgent::new()));
        let mut s = mux.subscribe("s1", client_ref("c1")).await;
        let r1 = {
            let mux = mux.clone();
            tokio::spawn(async move { mux.request_permission("s1", params(0)).await })
        };
        let id1 = minted_request_id(&mut s).await;
        let r2 = {
            let mux = mux.clone();
            tokio::spawn(async move { mux.request_permission("s1", params(0)).await })
        };
        let id2 = minted_request_id(&mut s).await;
        assert_ne!(id1, id2, "hub must mint distinct permission request ids");

        // Settle both so nothing leaks.
        mux.permission_reply(id1, allow_once()).await.unwrap();
        mux.permission_reply(id2, deny()).await.unwrap();
        r1.await.unwrap().unwrap();
        r2.await.unwrap().unwrap();
    }

    /// Invariant M-1 supervisor: dropping the prompt future mid-turn must
    /// mark the turn done (lock released) AND cancel the agent's turn.
    #[tokio::test]
    async fn dropped_prompt_future_cancels_agent_turn_and_releases_lock() {
        // A mock whose turn runs until cancelled.
        struct LongAgent {
            cancelled: Arc<StdMutex<bool>>,
        }
        impl AgentLink for LongAgent {
            fn prompt(
                &self,
                _session_id: String,
                _blocks: Vec<ContentBlock>,
            ) -> BoxedAgentFuture<Result<PromptResponse, String>> {
                let cancelled = Arc::clone(&self.cancelled);
                Box::pin(async move {
                    while !*cancelled.lock().unwrap() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Ok(PromptResponse::new(StopReason::Cancelled))
                })
            }

            fn take_updates(&self) -> Option<mpsc::Receiver<SessionNotification>> {
                None
            }

            fn cancel(&self, _session_id: String) -> BoxedAgentFuture<Result<(), String>> {
                *self.cancelled.lock().unwrap() = true;
                Box::pin(async { Ok(()) })
            }
        }

        let mock = Arc::new(LongAgent {
            cancelled: Arc::new(StdMutex::new(false)),
        });
        let mux = Arc::new(SessionMux::with_default_arc(mock.clone()));
        let _s = mux.subscribe("s1", client_ref("c1")).await;

        // Start a turn and drop its future mid-turn (client disconnect).
        let turn = {
            let mux = mux.clone();
            tokio::spawn(async move { mux.prompt("s1", vec![text_block("long")]).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        turn.abort();

        // Wait for the supervisor to cancel the agent.
        let deadline = Duration::from_secs(2);
        let start = std::time::Instant::now();
        while !*mock.cancelled.lock().unwrap() {
            assert!(
                start.elapsed() < deadline,
                "agent turn was never cancelled after prompt future dropped"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // And the turn lock is released: a fresh prompt starts cleanly.
        let next = mux.prompt("s1", vec![text_block("next")]).await;
        assert!(
            next.is_ok(),
            "lock not released after dropped turn: {next:?}"
        );
    }

    /// B1 seam at mux level: an AGENT-originated permission question
    /// (from the hub's client-side ACP handler) carries the agent's
    /// request id through the broadcast; the subscriber replies with the
    /// hub-minted id, and the winning outcome returns tagged with the
    /// agent's id so the server can answer the right JSON-RPC request.
    #[tokio::test]
    async fn agent_permission_keeps_the_agent_request_id() {
        let mock = Arc::new(MockAgent::new());
        let mux = Arc::new(SessionMux::with_default_arc(mock.clone()));
        let mut s = mux.subscribe("s1", client_ref("c1")).await;
        let answering = {
            let mux = mux.clone();
            tokio::spawn(async move {
                mux.agent_request_permission(
                    "s1",
                    RequestPermissionRequest::new(
                        SessionId::new("s1"),
                        ToolCallUpdate::new(
                            ToolCallId::new("tc9"),
                            ToolCallUpdateFields::default(),
                        ),
                        Vec::new(),
                    ),
                    // A deliberately colliding agent id: correlation must
                    // survive even when it matches a subscriber id space.
                    1,
                )
                .await
            })
        };
        let id = minted_request_id(&mut s).await;
        mux.permission_reply(id, allow_once()).await.unwrap();
        let (outcome, agent_id) = answering.await.unwrap().unwrap();
        assert_eq!(outcome, allow_once());
        assert_eq!(agent_id, 1);
        // The resolved marker carries the hub id under the M1 snake_case
        // key (the same casing the TUI/webui consumers read).
        let resolved = wait_for_resolved(&mut s, id).await;
        assert_eq!(resolved.request_id, id);
    }

    /// M5: a client registered through `subscribe_updates` receives each
    /// broadcast exactly ONCE even after auto-subscribing to a session
    /// (the old dual-path delivered every envelope twice).
    #[tokio::test]
    async fn single_delivery_path_for_registered_clients() {
        let mux = Arc::new(SessionMux::new(MockAgent::new()));
        let client = mux.register_client("c1").await;
        let mut all = mux.subscribe_updates(&client).await.expect("stream");
        let _session_handle = mux.subscribe("s1", client).await;
        mux.broadcast(
            "s1",
            "_buran/testNote",
            MuxParams::Other(serde_json::json!({ "n": 1 })),
        )
        .await;
        let first = tokio::time::timeout(Duration::from_secs(2), all.recv())
            .await
            .expect("timed out")
            .expect("stream closed");
        assert_eq!(
            first.params,
            MuxParams::Other(serde_json::json!({ "n": 1 }))
        );
        // No duplicate: the next envelope (if any) must not be a second
        // copy of the same broadcast.
        let dup = tokio::time::timeout(Duration::from_millis(150), all.recv()).await;
        assert!(
            dup.is_err(),
            "broadcast delivered twice: single-path M5 violated"
        );
    }
}
