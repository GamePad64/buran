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
        })
    }

    fn mint_session_id(&self) -> String {
        let mut next = self.id_source.lock().unwrap();
        *next += 1;
        format!("hub-{}-{}", crate::state_file::now_millis(), next)
    }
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
    endpoints: HubEndpoints,
    caller: String,
    /// Cap atomicity (review focus): depth check → live-children count →
    /// registry upsert of the child entry must not interleave across
    /// concurrent spawns from multiple callers, or two racers can both
    /// pass a `max_children = 1` check and spawn two children. The spawn
    /// sequence (through the registry upsert AND the process spawn) runs
    /// under this mutex.
    spawn_lock: tokio::sync::Mutex<()>,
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
            spawn_lock: tokio::sync::Mutex::new(()),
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
    /// Atomicity: the whole check-and-claim sequence runs under one
    /// dedicated mutex — a concurrent spawn cannot slip between the cap
    /// count and the registry upsert. The process spawn itself also holds
    /// the lock: a slow handshake serializes further spawns rather than
    /// racing the cap, which is the conservative side of the trade.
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
        let _permit = self.spawn_lock.lock().await;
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
        let link = crate::agent::spawn_process_with(
            &entry,
            Arc::clone(&self.endpoints.delegator),
            self.endpoints.bundled_fs_fallback,
            None,
            self.endpoints.mux.clone(),
            Some(self.endpoints.mux.death_sender()),
        )
        .await
        .map_err(|e| {
            // Flip the claimed slot Dead: a failed spawn must not
            // permanently consume a cap slot.
            let mut dead = entry.clone();
            dead.state = SessionState::Dead {
                reason: e.to_string(),
            };
            // Best-effort: the registry handle cannot fail this.
            let registry = self.endpoints.registry.clone();
            tokio::spawn(async move { registry.upsert(dead).await });
            FacadeError::Spawn(e.to_string())
        })?;
        let mut stamped = entry;
        stamped.store_id = Some(link.agent_session_id().to_string());
        self.endpoints.registry.upsert(stamped).await;
        self.endpoints.mux.attach(&child_id, link).await;
        self.endpoints.mux.ensure_session_pump(&child_id).await;
        // Fire-and-forget initial prompt: the oneshot receiver is dropped
        // intentionally (`wait` in a later task follows the pump stream).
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
