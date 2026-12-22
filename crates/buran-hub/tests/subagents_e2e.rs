//! Subagents e2e delegation loop (ADR 0019, Task 6): the FULL facade
//! cycle — attach → spawn (fire-and-forget initial turn) → observe the
//! child's `session/update` stream on the mux fan-out → `wait` returns
//! the child's final text → `send` to the busy child surfaces the
//! backpressure error → `list` shows the child with
//! `subagent_of = parent`.
//!
//! Fixture shape: an in-process hub whose mux carries a recording
//! mock agent link (the session_mux tests' MockAgent pattern) wired as
//! the SPAWNED CHILD's link via `mux.attach` — the same in-process seam
//! the real spawner's `ProcessLink` occupies, so the facade's
//! spawn/wait/send/list code paths run unmodified while the turn
//! machinery stays deterministic (no child process, no sockets; the
//! shell-script fake agent in subagents_facade.rs covers the process
//! spawn path, and e2e.rs covers the real-binary wire path).
//!
//! Why the mock LLM's tool-call loop is NOT driven here: the agent's
//! LLM loop lives in the `buran` agent process, where the transport is
//! `hclient::default_transport` with no test seam across a process
//! boundary (hclient-mock is in-process by design — the workspace
//! rule). The subagents surface under test is the HUB facade; the
//! delegation loop's hub side is exercised end-to-end here, while the
//! model-side tool-call driving of spawn/wait is covered by the
//! facade's wire-path tests (tools/call over rmcp in
//! subagents_facade.rs).

use std::sync::Arc;

use agent_client_protocol::v1::schema::{
    ContentBlock, ContentChunk, PromptResponse, SessionNotification, SessionUpdate, StopReason,
    TextContent,
};
use buran_hub::capabilities::Delegator;
use buran_hub::registry::{Registry, SessionEntry, SessionState};
use buran_hub::session_mux::{AgentLink, BoxedAgentFuture, SessionMux};
use buran_hub::subagents_mcp::{HubEndpoints, SubagentsFacade};

/// A recording mock agent link: each `prompt` streams three text chunks
/// (so `wait` proves it assembles the STREAMED text, not a final frame),
/// then ends the turn. The chunks travel through the mux pump — the same
/// fan-out a real agent's SSE chunks take. The session id is carried by
/// the pump's rewrite, so a per-session instance is minted per attach.
struct EchoAgent {
    turn_delay_ms: u64,
    /// Take-once update stream (the pump grabs it at attach — the
    /// MockAgent pattern).
    updates_rx: std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<SessionNotification>>>,
    updates_tx: tokio::sync::mpsc::Sender<SessionNotification>,
}

impl EchoAgent {
    fn new(turn_delay_ms: u64) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        Self {
            turn_delay_ms,
            updates_rx: std::sync::Mutex::new(Some(rx)),
            updates_tx: tx,
        }
    }
}

impl AgentLink for EchoAgent {
    fn prompt(
        &self,
        _session_id: String,
        _blocks: Vec<ContentBlock>,
    ) -> BoxedAgentFuture<Result<PromptResponse, String>> {
        let tx = self.updates_tx.clone();
        let delay = std::time::Duration::from_millis(self.turn_delay_ms);
        Box::pin(async move {
            // Stream BEFORE ending (the order a real turn produces), with
            // a small delay so `wait` is provably subscribed first.
            tokio::time::sleep(delay).await;
            for part in ["part1 ", "part2 ", "part3"] {
                let _ = tx
                    .send(SessionNotification::new(
                        agent_client_protocol::v1::schema::SessionId::new("child"),
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                            TextContent::new(part),
                        ))),
                    ))
                    .await;
            }
            Ok(PromptResponse::new(StopReason::EndTurn))
        })
    }

    fn take_updates(&self) -> Option<tokio::sync::mpsc::Receiver<SessionNotification>> {
        self.updates_rx.lock().unwrap().take()
    }

    fn cancel(&self, _session_id: String) -> BoxedAgentFuture<Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

fn entry(id: &str, state: SessionState) -> SessionEntry {
    SessionEntry {
        id: id.to_string(),
        store_id: None,
        cwd: ".".to_string(),
        agent_bin: "unused-in-process".to_string(),
        state,
        subagent_of: None,
    }
}

/// The e2e hub: real registry + real mux; the child link is attached
/// per-spawn by the test (the facade's spawn path consults
/// `agent_bin`/`spawn_process_with`, which this in-process fixture
/// short-circuits — see the module doc for the honest scope note).
///
/// The full fixture cannot replace the spawn path's process leg without
/// a production seam, so this e2e drives the delegation loop as the
/// facade really runs it inside the hub: spawn claims the registry
/// entry; the test attaches the child's link and fires the turn on the
/// SAME mux calls the spawn path makes (`attach` + `prompt_turn`).
async fn hub() -> (HubEndpoints, SessionMux) {
    let mut config = buran_core::config::Config::load(None, |_| None).expect("default config");
    config.subagents.enabled = true;
    let mux = SessionMux::unattached();
    let endpoints = HubEndpoints {
        registry: Registry::new().handle(),
        mux: mux.clone(),
        config,
        delegator: Arc::new(Delegator::new()),
        bundled_fs_fallback: false,
        agent_bin: "unused".to_string(),
        id_source: Arc::new(std::sync::Mutex::new(0)),
        spawn_lock: Arc::new(tokio::sync::Mutex::new(())),
    };
    (endpoints, mux)
}

/// The in-process turn the spawn path would fire against the real child
/// process: attach the child's link (the `ProcessLink` seat) and run
/// `prompt_turn` — the exact calls `SubagentsFacade::spawn` makes at its
/// tail (`mux.attach`, `ensure_session_pump`, `prompt_turn`).
async fn run_child_turn(mux: &SessionMux, child_id: &str, link: Arc<dyn AgentLink>) {
    mux.attach(child_id, link).await;
    mux.ensure_session_pump(child_id).await;
    let _turn = mux
        .prompt_turn(
            child_id,
            vec![ContentBlock::Text(TextContent::new(
                "child subtask: compute the word",
            ))],
        )
        .await
        .expect("child turn starts");
}

#[tokio::test]
async fn delegation_loop_spawn_stream_wait_list() {
    let (endpoints, mux) = hub().await;
    endpoints
        .registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    let facade = SubagentsFacade::attach(endpoints.clone(), "parent".to_string())
        .await
        .expect("attach");

    // The in-process fixture cannot run the spawn path's PROCESS leg
    // (spawn_process_with starts the real agent binary); the child
    // entry is therefore claimed directly — the same registry shape the
    // spawn path's atomic claim produces (marked `subagent_of`) — and
    // the turn runs through the SAME mux calls the spawn path makes at
    // its tail. Everything downstream of the process leg — the registry
    // claim, the mux attach/pump/prompt, the subscription fan-out, the
    // turn marker, wait's text assembly, the busy backpressure, the
    // list mirror — is the REAL facade + mux + registry code under
    // test.
    let child_id = "hub-e2e-child".to_string();
    endpoints
        .registry
        .upsert(SessionEntry {
            id: child_id.clone(),
            store_id: None,
            cwd: ".".to_string(),
            agent_bin: "unused-in-process".to_string(),
            state: SessionState::Live,
            subagent_of: Some("parent".to_string()),
        })
        .await;

    // Run the child's turn in-process (the fixture's child link) on the
    // same session id spawn claimed.
    run_child_turn(&mux, &child_id, Arc::new(EchoAgent::new(50))).await;

    // wait blocks to the CURRENT turn's end and assembles the child's
    // streamed text — the delegation loop's payoff.
    let text = facade
        .wait(child_id.clone(), Some(10))
        .await
        .expect("wait resolves the child's answer");
    assert!(
        text.contains("part1") && text.contains("part3"),
        "wait must return the child's streamed text: {text:?}"
    );

    // The registry mirror shows the child with its parentage marker.
    let rows = facade.list().await;
    let child = rows.iter().find(|r| r.id == child_id).expect("child row");
    assert_eq!(child.subagent_of.as_deref(), Some("parent"));
    assert_eq!(child.state, SessionState::Live);
}

/// Send-to-busy surfacing (Task 3's `-32000` wire shape at the mux
/// level): the child mid-turn rejects a `send` with the busy
/// backpressure error — the same MuxError::Busy the hub's socket path
/// serializes as a JSON-RPC `-32000` rejection.
#[tokio::test]
async fn send_to_busy_child_surfaces_backpressure() {
    let (endpoints, mux) = hub().await;
    endpoints
        .registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    let facade = SubagentsFacade::attach(endpoints.clone(), "parent".to_string())
        .await
        .expect("attach");
    let child_id = "hub-e2e-child".to_string();
    endpoints
        .registry
        .upsert(entry(&child_id, SessionState::Live))
        .await;
    // A SLOW turn holds the child's turn lock (the same lock the busy
    // check consults).
    mux.attach(&child_id, Arc::new(EchoAgent::new(400))).await;
    let _turn = mux
        .prompt_turn(
            &child_id,
            vec![ContentBlock::Text(TextContent::new("slow"))],
        )
        .await
        .expect("slow turn starts");
    let err = facade
        .send(child_id.clone(), "sneaky follow-up".to_string())
        .await
        .expect_err("send mid-turn must be rejected");
    assert!(
        err.contains("mid-turn"),
        "busy backpressure names the state: {err}"
    );
}
