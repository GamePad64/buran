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
    #[error("agent error: {0}")]
    Agent(String),
}

/// Boxed future so the trait stays object-safe (`Arc<dyn AgentLink>`).
pub type BoxedAgentFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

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

/// A pending permission question: the oneshot the winning reply resolves.
/// The session id and original params are kept for the agent forward that
/// follows the win (`request_permission` re-reads them after the oneshot
/// fires) — the id key itself is the map key.
struct PendingPerm {
    #[allow(dead_code)] // consumed by the Task 6 agent-forward path
    session_id: String,
    #[allow(dead_code)] // same as above
    params: PermissionRequestParams,
    outcome_tx: oneshot::Sender<serde_json::Value>,
}

/// The session multiplexer. Cheap to clone; share across connection tasks.
#[derive(Clone)]
pub struct SessionMux {
    /// Agent used for sessions without a specific attachment.
    default_agent: Option<Arc<dyn AgentLink>>,
    /// Per-session agent overrides (Task 6 attaches spawned processes).
    agents: Arc<tokio::sync::Mutex<HashMap<String, Arc<dyn AgentLink>>>>,
    sessions: Arc<tokio::sync::Mutex<HashMap<String, Arc<SessionCore>>>>,
    /// Pending permission questions, keyed by hub-wide request id
    /// (mux-level because `_buran/permissionReply` carries no session id).
    pending_perms: Arc<tokio::sync::Mutex<HashMap<i64, PendingPerm>>>,
}

impl SessionMux {
    /// Mux whose sessions all talk to `agent` unless overridden by
    /// [`SessionMux::attach`].
    pub fn new(agent: impl AgentLink + 'static) -> Self {
        Self::with_default(Arc::new(agent))
    }

    /// Same, with an already-erased link.
    pub fn with_default(agent: Arc<dyn AgentLink>) -> Self {
        Self {
            default_agent: Some(agent),
            agents: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            pending_perms: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }

    /// Mux with no default agent: sessions only become promptable once
    /// [`SessionMux::attach`] gives them an agent (the hub's state until
    /// Task 6 wires spawning).
    pub fn unattached() -> Self {
        Self {
            default_agent: None,
            ..Self::with_default(Arc::new(NullAgent))
        }
        // `NullAgent` only satisfies the erased field type; `agent_for`
        // never returns it because `default_agent` is `None`.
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

    /// Spawn the broadcast pump for a session at most once.
    async fn ensure_pump(&self, session_id: &str, core: &Arc<SessionCore>) {
        if core.pump_started.set(()).is_err() {
            return;
        }
        let Some(agent) = self.agent_for(session_id).await else {
            return;
        };
        let Some(mut updates) = agent.take_updates() else {
            return;
        };
        let mux = self.clone();
        let core = core.clone();
        tokio::spawn(async move {
            while let Some(update) = updates.recv().await {
                mux.broadcast_to(&core, &update).await;
            }
        });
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
        agent
            .prompt(session_id.to_string(), blocks)
            .await
            .map_err(MuxError::Agent)
    }

    /// Broadcast a permission question to all subscribers and await the
    /// first `_buran/permissionReply`. The winner's outcome is the only
    /// response the agent sees; the losing subscribers receive a
    /// `_buran/permissionResolved` notification.
    pub async fn request_permission(
        &self,
        session_id: &str,
        mut params: PermissionRequestParams,
    ) -> Result<PermissionResponse, MuxError> {
        params.session_id = session_id.to_string();
        let core = self.core(session_id).await;
        let (outcome_tx, outcome_rx) = oneshot::channel();
        self.pending_perms.lock().await.insert(
            params.request_id,
            PendingPerm {
                session_id: session_id.to_string(),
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

        let outcome = outcome_rx.await.map_err(|_| MuxError::AlreadyResolved)?;

        // First reply won: the agent gets exactly one response.
        let agent = self
            .agent_for(session_id)
            .await
            .ok_or_else(|| MuxError::UnknownSession(session_id.to_string()))?;
        agent
            .request_permission(session_id.to_string(), params.clone(), outcome.clone())
            .await
            .map_err(MuxError::Agent)?;

        // Tell every subscriber (in particular the losers) that the
        // question is settled.
        self.broadcast_to(
            &core,
            &serde_json::json!({
                "method": PERMISSION_RESOLVED_METHOD,
                "params": {
                    "requestId": params.request_id,
                    "choice": outcome,
                },
            }),
        )
        .await;
        Ok(outcome)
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
        let _ = pending.outcome_tx.send(outcome);
        Ok(())
    }

    /// Push an arbitrary update envelope to every subscriber of a session.
    pub async fn broadcast(&self, session_id: &str, update: serde_json::Value) {
        let core = self.core(session_id).await;
        self.broadcast_to(&core, &update).await;
    }

    /// Fan `update` out to a core's subscribers, dropping closed channels.
    async fn broadcast_to(&self, core: &SessionCore, update: &serde_json::Value) {
        let mut subscribers = core.subscribers.lock().await;
        subscribers.retain(|_, tx| !tx.is_closed());
        for tx in subscribers.values() {
            // Bounded channel with headroom; a full subscriber channel is
            // dropped from the fan-out rather than stalling the pump.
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
    }

    impl MockAgent {
        fn new() -> Self {
            let (tx, rx) = mpsc::channel(64);
            Self {
                updates_tx: tx,
                updates_rx: StdMutex::new(Some(rx)),
                permission_answers: StdMutex::new(Vec::new()),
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
            Box::pin(async move {
                for i in 1..=3 {
                    let _ = tx
                        .send(serde_json::json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("chunk {i}") },
                        }))
                        .await;
                }
                tokio::time::sleep(delay).await;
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
    }

    fn client_ref(name: &str) -> ClientRef {
        ClientRef(name.to_string())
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
        let mux = Arc::new(SessionMux::with_default(mock.clone()));
        let _s1 = mux.subscribe("s1", client_ref("c1")).await;
        let mut s2 = mux.subscribe("s1", client_ref("c2")).await;

        let request = {
            let mux = mux.clone();
            tokio::spawn(async move { mux.request_permission("s1", params(7)).await })
        };
        // Let the broadcast land before answering.
        tokio::time::sleep(Duration::from_millis(10)).await;

        // First reply wins.
        mux.permission_reply(7, allow_once()).await.unwrap();
        let outcome = request.await.unwrap().unwrap();
        assert_eq!(outcome, allow_once());

        // The agent got exactly one response.
        let answers = mock.permission_answers();
        assert_eq!(answers.len(), 1, "agent saw {answers:?}");
        assert_eq!(answers[0], allow_once());

        // The other subscriber is told the question is settled.
        let resolved = wait_for_resolved(&mut s2, 7).await;
        assert_eq!(resolved["params"]["choice"], allow_once());

        // A late reply for the same id is rejected.
        let err = mux.permission_reply(7, deny()).await.unwrap_err();
        assert!(matches!(err, MuxError::AlreadyResolved));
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
}
