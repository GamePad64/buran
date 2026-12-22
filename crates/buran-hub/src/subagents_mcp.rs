//! Hub-side subagent delegation facade (ADR 0019, accepted 2026-12-22).
//! A plain MCP-over-stdio server from the agent session's perspective
//! (registered in .mcp.json); in-process it is the hub's own code
//! calling RegistryHandle/SessionMux directly. Caller identity: the
//! agent process passes its hub session id down one hop (BURAN_SESSION_ID,
//! minted by the agent at spawn time); the hub validates the claim
//! structurally against the registry — the env var is a claim, not the
//! authority. This removes ADR 0011's sharp edge (env writes crossing
//! processes): the hub-side validation is the only trust root.

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::model::ServerConfig;
use rmcp::{ErrorData as McpError, ServerHandler, tool, tool_handler, tool_router};

use crate::registry::{RegistryHandle, SessionEntry, SessionState};
use crate::session_mux::SessionMux;

/// Everything the facade needs from the hub. Later tasks (spawn/send/wait)
/// add methods to the facade over these same handles — the struct exists
/// so the attach route can hand one bundle across.
pub struct HubEndpoints {
    pub registry: RegistryHandle,
    pub mux: SessionMux,
    pub config: buran_core::config::Config,
}

#[derive(Debug, thiserror::Error)]
pub enum FacadeError {
    #[error("unknown session: {0}")]
    UnknownSession(String),
    #[error("session {0} is not live")]
    NotLive(String),
    #[error("subagents disabled in config")]
    Disabled,
}

/// The tool-set facade over the hub for one caller session. The caller id
/// is validated at attach time against the registry; every later method
/// (`spawn`/`send`/`wait` in later tasks) is attributed to it.
pub struct SubagentsFacade {
    endpoints: HubEndpoints,
    #[allow(dead_code)] // spawn/send/wait (Task 2+) attribute to the caller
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
