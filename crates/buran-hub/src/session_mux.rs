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
//!   `_buran/permissionResolved {requestId, choice}` notification, and any
//!   later reply for the same id is rejected with `MuxError::AlreadyResolved`.
//!
//! The mux talks to agents through the [`AgentLink`] trait (the surface
//! `agent::AgentProcess` exposes: prompt, permission request, take-once
//! update stream) so tests run against an in-process [`MockAgent`] with no
//! child processes; [`ProcessLink`] adapts a real spawned `AgentProcess`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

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

/// One subscriber's stream of session updates (already JSON envelopes:
/// agent `session/update` payloads plus `_buran/*` notifications).
pub type UpdateStream = mpsc::Receiver<serde_json::Value>;

/// Parameters of a permission question routed to subscribers.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PermissionRequestParams {
    /// Hub-wide permission request id (supplied by the hub, echoed by
    /// `_buran/permissionReply`).
    pub request_id: i64,
    /// Session the question belongs to.
    #[serde(default)]
    pub session_id: String,
    /// The agent's question payload, verbatim.
    #[serde(default)]
    pub request: serde_json::Value,
}

/// The outcome chosen by the winning subscriber (forwarded to the agent).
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
pub type SessionLoader = Arc<dyn Fn(String) -> BoxedAgentFuture<Result<(), String>> + Send + Sync>;

/// The surface the mux needs from an agent connection. `agent::spawn_agent`
/// produces a [`ProcessLink`]; tests use [`MockAgent`].
pub trait AgentLink: Send + Sync + 'static {
    /// Run one turn; resolves with the stop-reason result (JSON) when the
    /// agent finishes. Updates emitted during the turn flow through
    /// [`AgentLink::take_updates`], not here.
    fn prompt(
        &self,
        session_id: String,
        blocks: Vec<serde_json::Value>,
    ) -> BoxedAgentFuture<Result<serde_json::Value, String>>;

    /// Forward the winning permission outcome to the agent.
    fn request_permission(
        &self,
        session_id: String,
        params: PermissionRequestParams,
        outcome: serde_json::Value,
    ) -> BoxedAgentFuture<Result<serde_json::Value, String>>;

    /// Take the agent's update stream (once per agent connection).
    /// `None` when already taken.
    fn take_updates(&self) -> Option<mpsc::Receiver<serde_json::Value>>;

    /// Ask the agent to abort its current turn (ACP `session/cancel`).
    fn cancel(&self, session_id: String) -> BoxedAgentFuture<Result<(), String>>;
}

/// Per-session mux state.
struct SessionCore {
    /// Held for the duration of a turn; `try_lock` failure means Busy.
    turn_lock: tokio::sync::Mutex<()>,
    subscribers: tokio::sync::Mutex<HashMap<String, mpsc::Sender<serde_json::Value>>>,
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
    /// Monotonic source of hub-minted permission request ids (invariant
    /// M-2): the agent cannot be trusted to mint unique ids, and two
    /// concurrent questions must never collide.
    next_request_id: Arc<AtomicI64>,
    /// Resurrection seam for `session/load` (None = no restore support:
    /// every load errors). The real one spawns `buran serve --resume`.
    loader: Option<SessionLoader>,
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
            next_request_id: Arc::new(AtomicI64::new(1)),
            loader: None,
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

    /// The exact restored marker broadcast on a successful load.
    pub fn restored_marker(session_id: &str) -> serde_json::Value {
        serde_json::json!({
            "method": Self::SESSION_UPDATED_METHOD,
            "params": { "sessionId": session_id, "restored": true },
        })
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
        loader(session_id.to_string())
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
        self.broadcast(session_id, Self::restored_marker(session_id))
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
                Arc::new(SessionCore {
                    turn_lock: tokio::sync::Mutex::new(()),
                    subscribers: tokio::sync::Mutex::new(HashMap::new()),
                    pump_started: tokio::sync::OnceCell::new(),
                })
            })
            .clone()
    }

    async fn agent_for(&self, session_id: &str) -> Option<Arc<dyn AgentLink>> {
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
                mux.broadcast_to(&pump_core, &update).await;
            }
        });
        // Mark started only now: a concurrent racer that lost
        // `take_updates` returns without poisoning the cell.
        let _ = core.pump_started.set(());
    }

    /// Subscribe a client to a session's updates.
    pub async fn subscribe(&self, session_id: &str, client: ClientRef) -> UpdateStream {
        let core = self.core(session_id).await;
        let (tx, rx) = mpsc::channel(256);
        core.subscribers.lock().await.insert(client.key(), tx);
        self.ensure_pump(session_id, &core).await;
        rx
    }

    /// Run one turn. A concurrent turn in flight makes this return
    /// [`MuxError::Busy`] immediately — there is no queue.
    pub async fn prompt(
        &self,
        session_id: &str,
        blocks: Vec<serde_json::Value>,
    ) -> Result<serde_json::Value, MuxError> {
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
            agent,
            session_id: session_id.to_string(),
            worker: worker.abort_handle(),
        };
        // Wait for the worker; the guard stays alive for the whole await,
        // so a drop of THIS future aborts the worker + cancels the agent.
        let joined = worker.await;
        drop(guard);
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

    /// Broadcast a permission question to all subscribers and await the
    /// first `_buran/permissionReply`. The winner's outcome is the only
    /// response the agent sees; ALL subscribers (winners and losers) then
    /// receive a `_buran/permissionResolved` notification — including on
    /// agent-forward failure, so no subscriber keeps a forever-unanswerable
    /// prompt (I-1).
    ///
    /// Invariant M-2: the hub mints the permission request id (any id the
    /// caller supplied is overwritten), so concurrent questions never
    /// collide regardless of what the agent sent.
    pub async fn request_permission(
        &self,
        session_id: &str,
        mut params: PermissionRequestParams,
    ) -> Result<PermissionResponse, MuxError> {
        params.session_id = session_id.to_string();
        // Invariant M-2: the hub mints permission request ids — any id the
        // caller supplied is overwritten unconditionally (there is no
        // pre-fill path), so concurrent questions can never collide.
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
            &serde_json::json!({
                "method": "_buran/permissionRequest",
                "params": serde_json::to_value(&params)
                    .expect("PermissionRequestParams serialize"),
            }),
        )
        .await;

        // First reply wins (the map removal in `permission_reply` is the
        // atomic decision point). The params ride the oneshot so the
        // forward uses exactly the broadcast question.
        let (outcome, forwarded_params) =
            outcome_rx.await.map_err(|_| MuxError::AlreadyResolved)?;

        // Forward to the agent; on ANY exit path from here on, subscribers
        // must learn the question is settled.
        let agent = self
            .agent_for(session_id)
            .await
            .ok_or_else(|| MuxError::UnknownSession(session_id.to_string()));
        let forward: Result<Result<serde_json::Value, String>, String> = match agent {
            Ok(agent) => Ok(agent
                .request_permission(session_id.to_string(), forwarded_params, outcome.clone())
                .await),
            Err(error) => Err(error.to_string()),
        };

        // Tell every subscriber the question is settled — with the winning
        // choice on success, or an error marker when the forward failed
        // (subscribers must dismiss their pending prompt either way).
        let settled_choice = match &forward {
            Ok(Ok(_)) => outcome.clone(),
            Ok(Err(error)) => serde_json::json!({ "error": error }),
            Err(error) => serde_json::json!({ "error": error }),
        };
        self.broadcast_to(
            &core,
            &serde_json::json!({
                "method": PERMISSION_RESOLVED_METHOD,
                "params": {
                    "requestId": params.request_id,
                    "choice": settled_choice,
                },
            }),
        )
        .await;

        match forward {
            Ok(Ok(_)) => Ok(outcome),
            Ok(Err(error)) => Err(MuxError::Agent(error)),
            Err(error) => Err(MuxError::Agent(error)),
        }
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

    /// Push an arbitrary update envelope to every subscriber of a session.
    pub async fn broadcast(&self, session_id: &str, update: serde_json::Value) {
        let core = self.core(session_id).await;
        self.broadcast_to(&core, &update).await;
    }

    /// Fan `update` out to a core's subscribers, dropping closed channels.
    ///
    /// Fan-out semantics (M-1): `try_send` against each subscriber's
    /// bounded (256-slot) channel. A subscriber whose channel is FULL
    /// silently skips THIS update (it is not evicted and keeps receiving
    /// later ones); a subscriber whose channel is CLOSED is removed from
    /// the fan-out entirely. Nothing here can stall the pump — backpressure
    /// is the subscriber's problem.
    async fn broadcast_to(&self, core: &SessionCore, update: &serde_json::Value) {
        let mut subscribers = core.subscribers.lock().await;
        subscribers.retain(|_, tx| !tx.is_closed());
        for tx in subscribers.values() {
            let _ = tx.try_send(update.clone());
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
        _blocks: Vec<serde_json::Value>,
    ) -> BoxedAgentFuture<Result<serde_json::Value, String>> {
        Box::pin(async { Err("no agent".into()) })
    }

    fn request_permission(
        &self,
        _session_id: String,
        _params: PermissionRequestParams,
        _outcome: serde_json::Value,
    ) -> BoxedAgentFuture<Result<serde_json::Value, String>> {
        Box::pin(async { Err("no agent".into()) })
    }

    fn take_updates(&self) -> Option<mpsc::Receiver<serde_json::Value>> {
        None
    }

    fn cancel(&self, _session_id: String) -> BoxedAgentFuture<Result<(), String>> {
        Box::pin(async { Err("no agent".into()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    /// In-process agent double: `prompt` emits three chunk updates then a
    /// stop reason (with a small delay so the busy-prompt race is
    /// observable), permission outcomes are recorded for assertions.
    struct MockAgent {
        updates_tx: mpsc::Sender<serde_json::Value>,
        updates_rx: StdMutex<Option<mpsc::Receiver<serde_json::Value>>>,
        permission_answers: StdMutex<Vec<serde_json::Value>>,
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
                permission_answers: StdMutex::new(Vec::new()),
                cancelled: Arc::new(StdMutex::new(false)),
                turn_delay: Duration::from_millis(50),
            }
        }

        fn permission_answers(&self) -> Vec<serde_json::Value> {
            self.permission_answers.lock().unwrap().clone()
        }
    }

    impl AgentLink for MockAgent {
        fn prompt(
            &self,
            _session_id: String,
            _blocks: Vec<serde_json::Value>,
        ) -> BoxedAgentFuture<Result<serde_json::Value, String>> {
            let tx = self.updates_tx.clone();
            let delay = self.turn_delay;
            // The flag lives behind an Arc so the prompt future can own a
            // handle across awaits; `cancel` sets it and each poll point
            // in the turn checks it.
            let cancelled = Arc::clone(&self.cancelled);
            Box::pin(async move {
                for i in 1..=3 {
                    if *cancelled.lock().unwrap() {
                        return Ok(serde_json::json!({ "stopReason": "cancelled" }));
                    }
                    let _ = tx
                        .send(serde_json::json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("chunk {i}") },
                        }))
                        .await;
                }
                tokio::time::sleep(delay).await;
                // A cancel that lands during the delay ends the turn early.
                if *cancelled.lock().unwrap() {
                    return Ok(serde_json::json!({ "stopReason": "cancelled" }));
                }
                Ok(serde_json::json!({ "stopReason": "end_turn" }))
            })
        }

        fn request_permission(
            &self,
            _session_id: String,
            _params: PermissionRequestParams,
            outcome: serde_json::Value,
        ) -> BoxedAgentFuture<Result<serde_json::Value, String>> {
            self.permission_answers
                .lock()
                .unwrap()
                .push(outcome.clone());
            Box::pin(async move { Ok(outcome) })
        }

        fn take_updates(&self) -> Option<mpsc::Receiver<serde_json::Value>> {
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
            _blocks: Vec<serde_json::Value>,
        ) -> BoxedAgentFuture<Result<serde_json::Value, String>> {
            Box::pin(async { Err("unused".into()) })
        }

        fn request_permission(
            &self,
            _session_id: String,
            _params: PermissionRequestParams,
            _outcome: serde_json::Value,
        ) -> BoxedAgentFuture<Result<serde_json::Value, String>> {
            Box::pin(async { Err("unused".into()) })
        }

        fn take_updates(&self) -> Option<mpsc::Receiver<serde_json::Value>> {
            None
        }

        fn cancel(&self, _session_id: String) -> BoxedAgentFuture<Result<(), String>> {
            Box::pin(async { Err("unused".into()) })
        }
    }

    /// The loader double: records the id (the resurrection assertion).
    fn loader_of(agent: Arc<LoadAgent>) -> SessionLoader {
        Arc::new(move |session_id: String| {
            agent.loaded.lock().unwrap().push(session_id.clone());
            Box::pin(async move { Ok(()) })
        })
    }
    fn text_block(text: &str) -> serde_json::Value {
        serde_json::json!({ "type": "text", "text": text })
    }

    fn params(request_id: i64) -> PermissionRequestParams {
        PermissionRequestParams {
            request_id,
            session_id: "s1".into(),
            request: serde_json::json!({ "title": "run tool" }),
        }
    }

    fn allow_once() -> serde_json::Value {
        serde_json::json!({ "optionId": "allow_once", "kind": "allow_once" })
    }

    fn deny() -> serde_json::Value {
        serde_json::json!({ "optionId": "reject", "kind": "reject_once" })
    }

    /// Drain exactly `n` updates with a timeout (test failure, not hang).
    async fn collect(stream: &mut UpdateStream, n: usize) -> Vec<serde_json::Value> {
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
    async fn wait_for_resolved(stream: &mut UpdateStream, request_id: i64) -> serde_json::Value {
        loop {
            let update = tokio::time::timeout(Duration::from_secs(2), stream.recv())
                .await
                .expect("timed out waiting for permissionResolved")
                .expect("update stream closed early");
            if update["method"] == PERMISSION_RESOLVED_METHOD
                && update["params"]["requestId"] == request_id
            {
                return update;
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
            if update["method"] == "_buran/permissionRequest" {
                return update["params"]["request_id"].as_i64().expect("id");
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
        assert_eq!(u1[0]["sessionUpdate"], "agent_message_chunk");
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

        // The agent got exactly one response.
        let answers = mock.permission_answers();
        assert_eq!(answers.len(), 1, "agent saw {answers:?}");
        assert_eq!(answers[0], allow_once());

        // The other subscriber is told the question is settled.
        let resolved = wait_for_resolved(&mut s2, id).await;
        assert_eq!(resolved["params"]["choice"], allow_once());

        // A late reply for the same id is rejected.
        let err = mux.permission_reply(id, deny()).await.unwrap_err();
        assert!(matches!(err, MuxError::AlreadyResolved));
    }

    #[tokio::test]
    async fn forward_failure_still_broadcasts_resolved_marker() {
        // An unattached mux has no default agent, so after the reply wins,
        // the agent forward fails (UnknownSession path).
        let mux = Arc::new(SessionMux::unattached());
        let mut s1 = mux.subscribe("s1", client_ref("c1")).await;

        // The forward fails because the mux is unattached (`agent_for`
        // returns None after the win).
        let request = {
            let mux = mux.clone();
            tokio::spawn(async move { mux.request_permission("s1", params(0)).await })
        };
        let id = minted_request_id(&mut s1).await;
        mux.permission_reply(id, allow_once()).await.unwrap();

        // The caller sees the forward error...
        assert!(request.await.unwrap().is_err());

        // ...but the subscriber still learns the question is settled, with
        // an error marker instead of a choice — no forever-pending prompt.
        let resolved = wait_for_resolved(&mut s1, id).await;
        assert!(
            resolved["params"]["choice"].get("error").is_some(),
            "expected error marker, got {resolved}"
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
        assert_eq!(updates[0]["sessionUpdate"], "agent_message_chunk");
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
        assert_eq!(result["stopReason"], "cancelled");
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
        let mut s1 = mux.subscribe("a", client_ref("c1")).await;
        let mut s2 = mux.subscribe("b", client_ref("c2")).await;
        mux.broadcast("a", serde_json::json!({ "note": 1 })).await;
        let got = tokio::time::timeout(Duration::from_millis(200), s1.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got["note"], 1);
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

        // Both subscribers get the restored marker.
        let u1 = collect(&mut s1, 1).await;
        let u2 = collect(&mut s2, 1).await;
        for (u, name) in [(u1[0].clone(), "c1"), (u2[0].clone(), "c2")] {
            assert_eq!(u, SessionMux::restored_marker("s1"), "{name} saw {u:?}");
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
                _blocks: Vec<serde_json::Value>,
            ) -> BoxedAgentFuture<Result<serde_json::Value, String>> {
                let cancelled = Arc::clone(&self.cancelled);
                Box::pin(async move {
                    while !*cancelled.lock().unwrap() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Ok(serde_json::json!({ "stopReason": "cancelled" }))
                })
            }

            fn request_permission(
                &self,
                _session_id: String,
                _params: PermissionRequestParams,
                _outcome: serde_json::Value,
            ) -> BoxedAgentFuture<Result<serde_json::Value, String>> {
                Box::pin(async { Err("unused".into()) })
            }

            fn take_updates(&self) -> Option<mpsc::Receiver<serde_json::Value>> {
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
}
