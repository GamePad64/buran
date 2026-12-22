//! Hub-side subagent delegation facade (ADR 0019, accepted 2026-12-22).
//! A plain MCP-over-stdio server from the agent session's perspective
//! (registered in .mcp.json); in-process it is the hub's own code
//! calling RegistryHandle/SessionMux directly. Caller identity: the
//! agent process passes its hub session id down one hop (BURAN_SESSION_ID,
//! minted by the agent at spawn time); the hub validates the claim
//! structurally against the registry — the env var is a claim, not the
//! authority. This removes ADR 0011's sharp edge (env writes crossing
//! processes): the hub-side validation is the only trust root.

use std::sync::Arc;

use agent_client_protocol::v1::schema::{ContentBlock, TextContent};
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

    fn mint_session_id(&self) -> String {
        let mut next = self.id_source.lock().unwrap();
        *next += 1;
        format!("hub-{}-{}", crate::state_file::now_millis(), next)
    }
}

/// Arguments of the MCP `send` tool (rmcp extracts tool parameters from
/// the arguments object via `Parameters<T>` — bare scalar parameters are
/// not context-extractable).
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SendParams {
    pub session_id: String,
    pub prompt: String,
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
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl SubagentsFacade {
    pub async fn attach(
        endpoints: HubEndpoints,
        claimed_session: String,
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
        tracing::info!(caller = %claimed_session, "subagents facade attached");
        Ok(Self {
            endpoints,
            caller: claimed_session,
            tool_router: Self::tool_router(),
        })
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
        stamped.store_id = Some(link.agent_session_id().to_string());
        self.endpoints.registry.upsert(stamped).await;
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

    /// MCP `list` tool (Task 1 skeleton; spawn/send/wait come later).
    /// Returns a JSON array of `{id, state, cwd}`.
    #[tool(description = "List hub-managed agent sessions (id, state, cwd)")]
    async fn list_tool(
        &self,
    ) -> Result<rmcp::handler::server::wrapper::Json<Vec<serde_json::Value>>, McpError> {
        let sessions: Vec<serde_json::Value> = self
            .list()
            .await
            .into_iter()
            .map(|e| {
                serde_json::json!({
                    "id": e.id,
                    "state": e.state,
                    "cwd": e.cwd,
                })
            })
            .collect();
        Ok(rmcp::handler::server::wrapper::Json(sessions))
    }

    /// MCP `send` tool: prompt a live sibling/top-level session. Errors
    /// surface in the result payload (the MCP shape: the model reads
    /// them), not as JSON-RPC errors.
    #[tool(description = "Send a prompt to a live hub agent session (session_id, prompt)")]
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
        .with_instructions("Hub-side subagent delegation (ADR 0019)")
    }
}
