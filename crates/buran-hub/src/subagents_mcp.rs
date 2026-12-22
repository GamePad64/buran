//! Hub-side subagent delegation facade (ADR 0019, accepted 2026-12-22).
//! A plain MCP-over-stdio server from the agent session's perspective
//! (registered in .mcp.json); in-process it is the hub's own code
//! calling RegistryHandle/SessionMux directly. Caller identity: the HUB
//! exports BURAN_SESSION_ID=<hub session id> into the spawned agent
//! child's environment at spawn time (the hub owns the spawn, so it is
//! the claim's authority — nothing mutates a foreign process's environ);
//! the facade process inherits it and the hub validates the claim
//! against the registry — the env var is a claim, not the authority.

use std::sync::Arc;

use agent_client_protocol::v1::schema::{ContentBlock, SessionUpdate, TextContent};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::model::ServerConfig;
use rmcp::{ErrorData as McpError, ServerHandler, tool, tool_handler, tool_router};

use crate::registry::{RegistryHandle, SessionEntry, SessionState};
use crate::session_mux::SessionMux;

/// Everything the facade needs from the hub. Later tasks (send/wait) add
/// methods to the facade over these same handles — the struct exists so
/// the attach route can hand one bundle across.
#[derive(Clone)]
pub struct HubEndpoints {
    pub registry: RegistryHandle,
    pub mux: SessionMux,
    pub config: buran_core::config::Config,
    /// fs/terminal delegation to capable subscriber clients (the same
    /// delegator every `session/new` spawn binds its child's inbound
    /// requests to).
    pub delegator: Arc<crate::capabilities::Delegator>,
    /// Whether spawned agents may serve fs from their bundled MCP fallback.
    pub bundled_fs_fallback: bool,
    /// The agent binary the spawn path starts children with (the same
    /// `default_agent_bin()` resolution the `session/new` handler uses).
    /// A field rather than a re-resolution so tests can point spawns at a
    /// fake-agent script without touching PATH.
    pub agent_bin: String,
    /// Monotonic id source for the hub-<millis>-<n> session ids. The
    /// `session/new` handler's counter is per-connection; the facade has
    /// no connection, so it owns one (Arc'd: facade clones share it).
    pub id_source: Arc<std::sync::Mutex<u64>>,
    /// Cap atomicity (review round 2): the depth check → live-children
    /// count → registry upsert sequence must not interleave across
    /// concurrent spawns. The lock lives HERE, not on the facade —
    /// endpoints are shared hub state (every caller's facade clones the
    /// same bundle), so the exclusion is hub-global; a per-facade lock
    /// would only serialize one caller's spawns against each other and
    /// let two different callers race past `max_children`.
    pub spawn_lock: Arc<tokio::sync::Mutex<()>>,
}

impl HubEndpoints {
    /// The hub-state-shaped endpoints the attach route builds (the same
    /// agent binary the `session/new` spawner resolves). Config load
    /// failure propagates — the hub v1 uses SERVER-SIDE config only, so
    /// a broken config is an honest error, not a silent default.
    pub fn from_hub_state(state: &crate::server::HubState) -> Result<Self, String> {
        Ok(Self {
            registry: state.registry.clone(),
            mux: (*state.mux).clone(),
            config: buran_core::config::Config::load(
                std::env::current_dir().ok().as_deref(),
                |var| std::env::var(var).ok(),
            )
            .map_err(|e| format!("config load failed: {e}"))?,
            delegator: Arc::clone(&state.delegator),
            bundled_fs_fallback: state.bundled_fs_fallback,
            agent_bin: crate::server::default_agent_bin(),
            id_source: Arc::new(std::sync::Mutex::new(0)),
            spawn_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// The STANDALONE-facade endpoints (`buran subagents --serve`, the
    /// "serve standalone = special mode" case): the hub owns the
    /// registry/mux, so the in-process handles here are placeholders (a
    /// fresh empty registry, an unattached mux). The caller identity and
    /// depth rule ARE validated for real — the `--serve` entry performs
    /// the `_buran/subagentsAttach` round-trip over the hub socket
    /// BEFORE building endpoints, and attach re-validates against the
    /// hub through that same round-trip. The four tool bodies still read
    /// the in-process handles, so tool calls served by a standalone
    /// facade see an empty hub; routing them through a socket bridge
    /// (a `send_raw` per tool against the hub's dispatch) is the
    /// documented follow-up. The status CLI reads the hub over the
    /// socket directly and is unaffected.
    pub fn from_env_cwd() -> Result<Self, String> {
        Ok(Self {
            registry: crate::registry::Registry::new().handle(),
            mux: crate::session_mux::SessionMux::unattached(),
            config: buran_core::config::Config::load(
                std::env::current_dir().ok().as_deref(),
                |var| std::env::var(var).ok(),
            )
            .map_err(|e| format!("config load failed: {e}"))?,
            delegator: Arc::new(crate::capabilities::Delegator::new()),
            bundled_fs_fallback: false,
            agent_bin: crate::server::default_agent_bin(),
            id_source: Arc::new(std::sync::Mutex::new(0)),
            spawn_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    fn mint_session_id(&self) -> String {
        let mut next = self.id_source.lock().unwrap();
        *next += 1;
        format!("hub-{}-{}", crate::state_file::now_millis(), next)
    }
}

/// Arguments of the MCP `spawn` tool (rmcp extracts tool parameters from
/// the arguments object via `Parameters<T>` — bare scalar parameters are
/// not context-extractable).
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SpawnParams {
    pub prompt: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

/// One row of the MCP `list` tool's result: the hub registry entry as the
/// model picks a `send`/`wait` target (the `subagent_of` marker makes
/// parentage visible).
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub struct ListRow {
    pub id: String,
    /// The registry entry's lifecycle state, serialized in place (the
    /// registry's serde shape: `"Live"` / `{ "Dead": { "reason": … } }`).
    #[schemars(schema_with = "list_row_state_schema")]
    pub state: SessionState,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_of: Option<String>,
}

/// Hand-written schema for `SessionState` (the registry type carries no
/// `schemars` derive — its serde shape is a unit variant or a struct
/// variant, which the JSON Schema below mirrors loosely as a string or
/// object; the schema is documentation for the model, not validation).
fn list_row_state_schema(_gen: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "description": "session lifecycle state: \"Live\" or {\"Dead\": {\"reason\": string}}",
        "type": ["string", "object"],
    })
}

/// The MCP `list` tool's result object.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub struct ListResult {
    pub sessions: Vec<ListRow>,
}

/// Arguments of the MCP `send` tool (rmcp extracts tool parameters from
/// the arguments object via `Parameters<T>` — bare scalar parameters are
/// not context-extractable).
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SendParams {
    pub session_id: String,
    pub prompt: String,
}

/// Arguments of the MCP `wait` tool (same `Parameters<T>` constraint as
/// `SendParams`).
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct WaitParams {
    pub session_id: String,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum FacadeError {
    #[error("unknown session: {0}")]
    UnknownSession(String),
    #[error("session {0} is not live")]
    NotLive(String),
    #[error("subagents disabled in config")]
    Disabled,
    #[error(
        "spawn rejected: depth limit — {0} is itself a subagent; subagents cannot spawn subagents (depth ≤ 2)"
    )]
    DepthLimit(String),
    #[error("spawn rejected: max_children cap ({cap}) — {live} live subagent(s)")]
    CapReached { cap: usize, live: usize },
    #[error(
        "spawn rejected: model override not supported in v1 (set [subagents].model in the hub config instead)"
    )]
    ModelOverride,
    #[error("spawn failed: {0}")]
    Spawn(String),
}

/// True when `entry` is itself a spawned subagent (its parent is
/// `caller`'s depth-check answer: a marked caller cannot spawn again).
pub fn is_descendant(entry: &SessionEntry, caller: &str) -> bool {
    entry.subagent_of.as_deref() == Some(caller)
}

/// The tool-set facade over the hub for one caller session. The caller id
/// is validated at attach time against the registry; every later method
/// (`spawn`/`send`/`wait`) is attributed to it.
pub struct SubagentsFacade {
    /// Public read-only for tests/introspection: e.g. asserting that two
    /// facades attached over the same hub state share one `spawn_lock`
    /// Arc (the cap race's hub-global exclusion).
    pub endpoints: HubEndpoints,
    caller: String,
    /// True when this facade is served standalone (`buran subagents
    /// --serve`): `call_tool` refuses every tool (the placeholder
    /// endpoints would answer dishonestly — see the call_tool override).
    standalone: bool,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl SubagentsFacade {
    pub async fn attach(
        endpoints: HubEndpoints,
        claimed_session: String,
    ) -> Result<Self, FacadeError> {
        Self::attach_depth_aware(endpoints, claimed_session, true).await
    }

    /// The depth-aware attach: `advertise_spawn = false` builds a facade
    /// whose `spawn` tool is withheld from the tool list (a depth-2 child
    /// still answers a direct `spawn` call — honestly, with the depth
    /// error — but the model never sees the tool; the honest-tool-list
    /// ruling). `SubagentsFacade::attach` is the full-tool-set attach.
    pub async fn attach_depth_aware(
        endpoints: HubEndpoints,
        claimed_session: String,
        advertise_spawn: bool,
    ) -> Result<Self, FacadeError> {
        Self::attach_full(endpoints, claimed_session, advertise_spawn, false).await
    }

    /// The standalone attach (`buran subagents --serve`): same caller
    /// validation, but the facade refuses tool calls (see the
    /// `call_tool` override) because its endpoints are placeholders.
    pub async fn attach_standalone(
        endpoints: HubEndpoints,
        claimed_session: String,
        advertise_spawn: bool,
    ) -> Result<Self, FacadeError> {
        Self::attach_full(endpoints, claimed_session, advertise_spawn, true).await
    }

    async fn attach_full(
        endpoints: HubEndpoints,
        claimed_session: String,
        advertise_spawn: bool,
        standalone: bool,
    ) -> Result<Self, FacadeError> {
        if !endpoints.config.subagents.enabled {
            return Err(FacadeError::Disabled);
        }
        let entry = endpoints
            .registry
            .get(&claimed_session)
            .await
            .ok_or_else(|| FacadeError::UnknownSession(claimed_session.clone()))?;
        if entry.state != SessionState::Live {
            return Err(FacadeError::NotLive(claimed_session));
        }
        let mut facade = Self {
            endpoints,
            caller: claimed_session.clone(),
            standalone,
            tool_router: Self::tool_router(),
        };
        if !advertise_spawn {
            // `spawn` is registered by `#[tool_router]` — the route is
            // structural, so a missing one is a compile-time-shaped bug;
            // a `false` return would mean the macro stopped emitting it.
            assert!(
                facade.tool_router.disable_route("spawn"),
                "the spawn route must exist (registered by #[tool_router])"
            );
        }
        tracing::info!(caller = %claimed_session, "subagents facade attached");
        Ok(facade)
    }

    /// The caller's own entry, freshly read (spawn/send/wait re-validate
    /// through the registry, not a stale attach-time snapshot).
    pub fn caller_id(&self) -> &str {
        &self.caller
    }

    /// The tool descriptors the router currently advertises (the tool
    /// list a depth-2 facade serves without `spawn`). Test/introspection
    /// surface for the withholding rule.
    pub fn tool_list_names(&self) -> Vec<rmcp::model::Tool> {
        self.tool_router.list_all()
    }

    /// Spawn a child agent as a LIVE HUB SESSION (ADR 0019, Task 2):
    /// registry entry minted and marked `subagent_of: Some(caller)`, the
    /// agent child process started and attached to the mux, and the
    /// initial prompt fired (fire-and-forget: the prompt's oneshot is
    /// dropped on purpose — `wait`, in a later task, subscribes to the
    /// pump). Returns the new hub session id.
    ///
    /// Atomicity: the check-and-claim sequence runs under one
    /// HUB-GLOBAL mutex (on `HubEndpoints`, shared by every caller's
    /// facade — a per-facade lock would let two callers race past the
    /// cap). The process spawn holds the lock too: a slow handshake
    /// serializes further spawns rather than racing the cap, which is
    /// the conservative side of the trade. The fire-and-forget prompt
    /// runs after the lock is released.
    pub async fn spawn(
        &self,
        prompt: String,
        cwd: Option<String>,
        model: Option<String>,
    ) -> Result<String, FacadeError> {
        // Task 3/4 wire the real send/wait; depth and the cap are enforced
        // here so a wrong caller cannot even start a child.
        let caller_entry = self
            .endpoints
            .registry
            .get(&self.caller)
            .await
            .ok_or_else(|| FacadeError::UnknownSession(self.caller.clone()))?;
        if caller_entry.state != SessionState::Live {
            return Err(FacadeError::NotLive(self.caller.clone()));
        }
        // Honest limitation, not a silent drop: v1 has no per-spawn model
        // plumbing (the child reads the hub's own config), so an explicit
        // override must fail loudly. `[subagents].model` is the config
        // knob (ADR 0015).
        if model.is_some() {
            return Err(FacadeError::ModelOverride);
        }
        let _permit = self.endpoints.spawn_lock.lock().await;
        // Depth ≤ 2: a caller that is itself a subagent cannot spawn.
        if caller_entry.subagent_of.is_some() {
            return Err(FacadeError::DepthLimit(self.caller.clone()));
        }
        // Cap: count LIVE entries marked as subagents (dead children free
        // their slot — the watcher flips them Dead).
        let live_children = self
            .endpoints
            .registry
            .list()
            .await
            .into_iter()
            .filter(|e| e.subagent_of.is_some() && e.state == SessionState::Live)
            .count();
        let cap = self.endpoints.config.subagents.max_children;
        if live_children >= cap {
            return Err(FacadeError::CapReached {
                cap,
                live: live_children,
            });
        }
        // Claim the slot BEFORE the spawn: the entry goes in marked, so a
        // concurrent spawn (once this lock releases) counts it.
        let child_id = self.endpoints.mint_session_id();
        let entry = SessionEntry {
            id: child_id.clone(),
            store_id: None,
            cwd: cwd.unwrap_or_else(|| caller_entry.cwd.clone()),
            agent_bin: self.endpoints.agent_bin.clone(),
            state: SessionState::Live,
            subagent_of: Some(self.caller.clone()),
        };
        self.endpoints.registry.upsert(entry.clone()).await;
        // Mirror of the `session/new` tail (extracted in Task 2): spawn
        // the child, stamp its transcript id, attach to the mux, start
        // the pump; a failed spawn leaves the entry Dead so the cap slot
        // frees itself.
        let link = match crate::agent::spawn_process_with(
            &entry,
            Arc::clone(&self.endpoints.delegator),
            self.endpoints.bundled_fs_fallback,
            None,
            self.endpoints.mux.clone(),
            Some(self.endpoints.mux.death_sender()),
            Some(&self.caller),
        )
        .await
        {
            Ok(link) => link,
            // Flip the claimed slot Dead synchronously-in-context: a failed
            // spawn must not permanently consume a cap slot (and the
            // registry handle's upsert is infallible — no error to thread).
            Err(e) => {
                let mut dead = entry;
                dead.state = SessionState::Dead {
                    reason: e.to_string(),
                };
                self.endpoints.registry.upsert(dead).await;
                return Err(FacadeError::Spawn(e.to_string()));
            }
        };
        let mut stamped = entry;
        let store_id = link.agent_session_id().to_string();
        stamped.store_id = Some(store_id.clone());
        self.endpoints.registry.upsert(stamped).await;
        // Durable parentage (ADR 0019; the design spec's transcript
        // marking): the PRIMARY stamp happens at the child's birth —
        // spawn passes the parent down as `--subagent --subagent-of`,
        // and the child writes its own head marker during `session/new`,
        // BEFORE its transcript writer ever contends with anyone. This
        // hub-side rewrite is the FALLBACK for a child that predates the
        // flag (a foreign agent_bin, an old binary): best-effort, bounded
        // retry against the child's flock, warn (never fail the spawn)
        // when even the retry loses.
        {
            let store = buran_core::store::Store::new(buran_core::store::Store::default_root());
            if let Err(e) = store.set_subagent_parent(&store_id, &self.caller) {
                tracing::warn!(
                    child = %child_id,
                    parent = %self.caller,
                    error = %e,
                    "subagent_of transcript stamp fallback failed (the child was spawned                      with --subagent-of, so its own birth-time mark is expected to hold)"
                );
            }
        }
        self.endpoints.mux.attach(&child_id, link).await;
        self.endpoints.mux.ensure_session_pump(&child_id).await;
        // Fire-and-forget initial prompt: the oneshot receiver is dropped
        // intentionally (`wait` in a later task follows the pump stream).
        // Released from the cap lock first — a slow turn must not block
        // further spawns (the claimed Live entry already counts, so
        // releasing before prompting stays cap-correct).
        drop(_permit);
        let _ = self
            .endpoints
            .mux
            .prompt_turn(
                &child_id,
                vec![ContentBlock::Text(TextContent::new(prompt))],
            )
            .await;
        tracing::info!(caller = %self.caller, child = %child_id, "subagent spawned");
        Ok(child_id)
    }

    /// Prompt an EXISTING live hub session (ADR 0019, Task 3):
    /// fire-and-forget like `spawn`'s initial prompt — the oneshot is
    /// dropped, `wait` (a later task) observes completion. Busy is the
    /// backpressure signal: a mid-turn target is rejected, not queued.
    /// Self-send is refused: the caller's own turn would deadlock on
    /// itself (the caller is mid-turn when it invokes this tool).
    pub async fn send(&self, session_id: String, prompt: String) -> Result<(), String> {
        if session_id == self.caller {
            return Err(format!(
                "refusing to send to the caller's own session ({session_id}); that would deadlock on your own turn"
            ));
        }
        let entry = self
            .endpoints
            .registry
            .get(&session_id)
            .await
            .ok_or_else(|| format!("unknown session: {session_id}"))?;
        if entry.state != SessionState::Live {
            return Err(format!(
                "session {session_id} is not live ({:?})",
                entry.state
            ));
        }
        match self
            .endpoints
            .mux
            .prompt_turn(
                &session_id,
                vec![ContentBlock::Text(TextContent::new(prompt))],
            )
            .await
        {
            Ok(_rx) => {
                tracing::info!(caller = %self.caller, target = %session_id, "subagents send");
                Ok(())
            }
            Err(crate::session_mux::MuxError::Busy) => Err(format!(
                "session {session_id} is mid-turn; retry later (busy is the backpressure signal)"
            )),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Mirror of the hub registry: which sessions exist (the caller picks
    /// a target from these for a later `spawn`/`send`).
    pub async fn list(&self) -> Vec<SessionEntry> {
        self.endpoints.registry.list().await
    }

    /// Block until a session's CURRENT TURN ends and return the final
    /// assistant text (ADR 0019, Task 4).
    ///
    /// Turn-end signal: a per-session watch-channel GENERATION counter
    /// that `prompt_turn`'s completion task bumps after the turn lock
    /// release and its 300 ms straggler hold (`SessionMux::
    /// turn_end_watcher`). The pump subscription is armed BEFORE the
    /// watcher, so by marker time the complete turn's chunks are
    /// collected or buffered (genuinely slow stragglers past the hold
    /// are lost to `wait`, the documented trade in `prompt_turn`).
    /// `wait` never prompts — spawn/send fire the turn; this rides
    /// along.
    ///
    /// Guards: the caller's own session is refused (the caller is
    /// mid-turn — it invoked this tool — so waiting would deadlock), and
    /// so is any of the caller's ancestors (one-step `subagent_of`
    /// walk; depth ≤ 2).
    ///
    /// Live: subscribe + await the marker; `timeout_secs` (default
    /// `config.subagents.timeout_secs`) bounds the wait with an honest
    /// error. A turn that completed inside the completion task's 300 ms
    /// window (lock released, bump pending) is recovered from the fresh
    /// subscription's buffer. Dead: the final agent step is read from
    /// the transcript via the store replay/fold reader (the
    /// resurrection path's own machinery); missing/unreadable
    /// transcript errors honestly.
    pub async fn wait(
        &self,
        session_id: String,
        timeout_secs: Option<u64>,
    ) -> Result<String, String> {
        if session_id == self.caller {
            return Err(format!(
                "refusing to wait on the caller's own session ({session_id}); the caller is mid-turn — waiting would deadlock"
            ));
        }
        // Ancestor walk: with depth ≤ 2 the caller's own entry tells the
        // whole story — if the caller is itself a subagent, its parent
        // is the only ancestor and is off-limits (waiting on an ancestor
        // that is waiting on this caller is a cycle).
        let caller_entry = self
            .endpoints
            .registry
            .get(&self.caller)
            .await
            .ok_or_else(|| format!("unknown session: {}", self.caller))?;
        if caller_entry.subagent_of.as_deref() == Some(session_id.as_str()) {
            return Err(format!(
                "refusing to wait on {session_id}: it is the caller's ancestor (a subagent cannot wait on its parent)"
            ));
        }
        let entry = self
            .endpoints
            .registry
            .get(&session_id)
            .await
            .ok_or_else(|| format!("unknown session: {session_id}"))?;
        if matches!(entry.state, SessionState::Dead { .. }) {
            return Self::final_text_from_transcript(&session_id, entry.store_id.as_deref());
        }
        self.wait_live(&session_id, timeout_secs).await
    }

    /// Live path: subscribe to the pump FIRST (chunks must not be
    /// missed), then await the CURRENT turn's end — the turn lock
    /// release, the same signal `prompt_turn`'s completion task gives
    /// after its 300 ms straggler hold — and extract the agent text the
    /// pump delivered. `wait` never prompts: spawn/send fire the turn,
    /// this only rides along. A quiet drain after the marker picks up
    /// chunks still buffered in the subscription channel.
    async fn wait_live(
        &self,
        session_id: &str,
        timeout_secs: Option<u64>,
    ) -> Result<String, String> {
        let secs = timeout_secs.unwrap_or(self.endpoints.config.subagents.timeout_secs);
        let mut updates = self
            .endpoints
            .mux
            .subscribe_direct(
                session_id,
                crate::session_mux::ClientRef(format!("subagents-wait-{session_id}")),
            )
            .await;
        let (mut marker, turn_in_flight) =
            match self.endpoints.mux.turn_end_watcher(session_id).await {
                Some(pair) => pair,
                None => {
                    return Err(format!(
                        "session {session_id}: no live mux session to wait on"
                    ));
                }
            };
        let mut text = String::new();
        let collect = |update: &crate::session_mux::AcpEnvelope, text: &mut String| {
            if let crate::session_mux::MuxParams::Update(notification) = &update.params
                && let SessionUpdate::AgentMessageChunk(chunk) = &notification.update
                && let ContentBlock::Text(t) = &chunk.content
            {
                text.push_str(&t.text);
            }
        };
        if !turn_in_flight {
            // The turn may have ended INSIDE the completion task's
            // 300 ms window (lock released, watch bump pending): the
            // fresh subscription already holds its chunks, so drain
            // non-blockingly and return them before erroring.
            while let Ok(update) = updates.try_recv() {
                collect(&update, &mut text);
            }
            if !text.is_empty() {
                return Ok(text);
            }
            return Err(format!(
                "session {session_id}: no turn in flight to wait on (spawn or send first; retry wait if a turn may be starting)"
            ));
        }
        let wait = async {
            loop {
                tokio::select! {
                    biased;
                    // The completion task releases the turn lock after
                    // its 300 ms straggler hold — reaching this arm
                    // means the tail chunks are already collected or
                    // buffered.
                    _ = marker.changed() => break,
                    update = updates.recv() => match update {
                        Some(update) => collect(&update, &mut text),
                        None => break,
                    },
                }
            }
            // Post-marker drain: the pump is concurrent with this task,
            // so buffered chunks land after the marker.
            while let Ok(update) = updates.try_recv() {
                collect(&update, &mut text);
            }
        };
        if tokio::time::timeout(std::time::Duration::from_secs(secs), wait)
            .await
            .is_err()
        {
            return Err(format!(
                "wait timed out after {secs}s; the session is still running"
            ));
        }
        if text.is_empty() {
            return Err(format!(
                "session {session_id}: the turn ended but no agent text arrived"
            ));
        }
        Ok(text)
    }

    /// Dead path: the final agent step's text from the transcript, via
    /// the SAME replay + fold machinery the resurrection path uses.
    /// Missing/unreadable transcript → honest error (no invented text).
    fn final_text_from_transcript(
        session_id: &str,
        store_id: Option<&str>,
    ) -> Result<String, String> {
        let Some(store_id) = store_id else {
            return Err(format!(
                "session {session_id} is Dead and no transcript holds a final answer"
            ));
        };
        let store = buran_core::store::Store::new(buran_core::store::Store::default_root());
        let records = store.replay(store_id).map_err(|e| match e {
            buran_core::store::StoreError::NotFound(_) => {
                format!("session {session_id} is Dead and no transcript holds a final answer")
            }
            other => format!("session {session_id}: transcript unreadable: {other}"),
        })?;
        let (history, _, _) = buran_core::atif::fold::fold_history(&records);
        let last = history
            .iter()
            .rev()
            .find(|m| m.role == buran_core::llm::Role::Assistant && m.content.is_some());
        match last {
            Some(m) => Ok(m.content.clone().expect("content checked above")),
            None => Err(format!(
                "session {session_id} is Dead and no transcript holds a final answer"
            )),
        }
    }

    /// MCP `spawn` tool: start a child agent on a subtask; returns the
    /// new hub session id immediately (fire-and-forget initial prompt —
    /// `wait` on the id collects the answer). Withheld from the tool
    /// list on a depth-2 facade.
    #[tool(
        name = "spawn",
        description = "Spawn a child agent on a subtask (prompt, cwd?, model?); returns its hub session id immediately. Wait on that id for the answer"
    )]
    async fn spawn_tool(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<
            SpawnParams,
        >,
    ) -> Result<rmcp::handler::server::wrapper::Json<serde_json::Value>, McpError> {
        match self.spawn(params.prompt, params.cwd, params.model).await {
            Ok(id) => Ok(rmcp::handler::server::wrapper::Json(
                serde_json::json!({ "session_id": id }),
            )),
            Err(e) => Ok(rmcp::handler::server::wrapper::Json(
                serde_json::json!({ "spawned": false, "error": e.to_string() }),
            )),
        }
    }

    /// MCP `list` tool: the hub registry mirror (id, state, cwd,
    /// parentage). Errors surface in the payload (the Tasks 3/4 shape).
    #[tool(
        name = "list",
        description = "List hub-managed agent sessions (id, state, cwd, subagent_of) — pick a send/wait target from these"
    )]
    async fn list_tool(
        &self,
    ) -> Result<rmcp::handler::server::wrapper::Json<ListResult>, McpError> {
        let sessions = self
            .list()
            .await
            .into_iter()
            .map(|e| ListRow {
                id: e.id,
                state: e.state,
                cwd: e.cwd,
                subagent_of: e.subagent_of,
            })
            .collect();
        Ok(rmcp::handler::server::wrapper::Json(ListResult {
            sessions,
        }))
    }

    /// MCP `send` tool: prompt a live sibling/top-level session. Errors
    /// surface in the result payload (the MCP shape: the model reads
    /// them), not as JSON-RPC errors.
    #[tool(
        name = "send",
        description = "Send a prompt to a live hub agent session (session_id, prompt). If the session is mid-turn (sent: false), retry the send after its turn ends — e.g. wait on it first, then send again"
    )]
    async fn send_tool(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<
            SendParams,
        >,
    ) -> Result<rmcp::handler::server::wrapper::Json<serde_json::Value>, McpError> {
        match self.send(params.session_id, params.prompt).await {
            Ok(()) => Ok(rmcp::handler::server::wrapper::Json(serde_json::json!({
                "sent": true
            }))),
            Err(e) => Ok(rmcp::handler::server::wrapper::Json(
                serde_json::json!({ "sent": false, "error": e }),
            )),
        }
    }

    /// MCP `wait` tool: block until a session's current turn ends;
    /// returns the final assistant text. Same payload-error shape as
    /// `send`.
    #[tool(
        name = "wait",
        description = "Wait for a hub agent session's current turn to end; returns its final text (session_id, timeout_secs?). Call this right after send/spawn; if it reports no turn in flight, retry — the turn may just have finished and its text is recovered from the stream buffer"
    )]
    async fn wait_tool(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<
            WaitParams,
        >,
    ) -> Result<rmcp::handler::server::wrapper::Json<serde_json::Value>, McpError> {
        match self.wait(params.session_id, params.timeout_secs).await {
            Ok(text) => Ok(rmcp::handler::server::wrapper::Json(
                serde_json::json!({ "done": true, "text": text }),
            )),
            Err(e) => Ok(rmcp::handler::server::wrapper::Json(
                serde_json::json!({ "done": false, "error": e }),
            )),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for SubagentsFacade {
    fn get_info(&self) -> ServerConfig {
        // rmcp 3.x: ServerConfig (builder) with instructions, same shape
        // as shell-mcp's server.
        ServerConfig::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build(),
        )
        .with_instructions(
            "Hub-side subagent delegation (ADR 0019): spawn a child agent on a subtask, \
             send follow-up prompts to live sessions, wait for a turn's final text, \
             list sessions. Pick ids from `list`; call `wait` right after `spawn`/`send`.",
        )
    }

    /// The STANDALONE guard (review round 1, Critical): when this facade
    /// is served by `buran subagents --serve` (the
    /// "serve standalone = special mode" case), the tool bodies would
    /// read the placeholder endpoints — a dishonest surface that
    /// returned WRONG answers with no error signal. Until the socket
    /// bridge routes the tool bodies through the hub's dispatch, the
    /// standalone path refuses EVERY tool call with a clear error; the
    /// tool LIST still advertises (the model sees the tools exist), and
    /// the attach round-trip that validated caller/depth stays real.
    /// The in-hub attach (`from_hub_state`) sets `standalone = false`
    /// and passes through untouched.
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, McpError> {
        if self.standalone {
            let name = request.name.clone();
            return Ok(
                rmcp::model::CallToolResult::error(vec![rmcp::model::ContentBlock::text(format!(
                    "tool `{name}` is not served by this standalone facade yet: the hub \
                     socket bridge is pending — the tools run inside the hub process; \
                     attach a facade there or retry after the bridge lands"
                ))])
                .into(),
            );
        }
        // In-hub path: the router (the #[tool_handler] dispatch the
        // derive would have generated).
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(tcc).await
    }
}
