//! Agent spawner: the hub's client half of ACP. Ports the child-spawn +
//! handshake pattern from `buran-tui`'s `acp_client.rs` (arg assembly,
//! ready-slot so early crashes reach the caller, handshake timeout), with
//! hub differences: `--cwd` is passed to the agent, `initialize` declares
//! fs + terminal capabilities (see `capabilities::advertise`), and the
//! child process is owned by the SDK's `ChildGuard` (spawned as its own
//! process-group leader and killed with the whole group when the ACP
//! connection drops) — so `AgentProcess` is deliberately childless:
//! holding the `connection` open IS holding the child alive, and closing
//! it is the kill path (registry liveness tracking rides the update
//! stream / `mark_dead`, not a raw child handle).
//!
//! `agent_bin` is a plain command string (shell-split via the SDK's
//! `AcpAgent::from_str`) with an override parameter so tests run a stub
//! `bash -c` script instead of the real `buran` binary.

use std::str::FromStr;
use std::time::Duration;

use std::sync::Mutex as StdMutex;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, InitializeRequest, NewSessionRequest, PermissionOption,
    PromptRequest, RequestPermissionRequest, SessionId, SessionNotification, ToolCallUpdate,
};
use agent_client_protocol::{AcpAgent, Client, on_receive_notification};
use tokio::sync::mpsc;

/// Ceiling on the spawn handshake: a hub session failing only at the first
/// prompt would look like a hang, so spawn fails loudly instead (same rule
/// as the TUI).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Errors raised while spawning/initializing an agent child.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("failed to spawn agent '{command}': {source}")]
    Spawn {
        command: Box<String>,
        source: Box<agent_client_protocol::Error>,
    },
    #[error("agent handshake failed: {0}")]
    Handshake(String),
    #[error("agent handshake timed out")]
    Timeout,
}

/// Take-once ready slot shared by the `connect_with` main_fn and the task
/// wrapper (first send wins).
type ReadySlot = std::sync::Arc<
    std::sync::Mutex<
        Option<
            tokio::sync::oneshot::Sender<
                Result<ConnectionTo<agent_client_protocol::Agent>, String>,
            >,
        >,
    >,
>;

/// A live spawned agent: the ACP connection (for requests; holding it
/// open holds the child alive — the SDK's `ChildGuard` kills the process
/// group when the connection drops) plus the update stream.
#[derive(Debug)]
pub struct AgentProcess {
    pub connection: ConnectionTo<agent_client_protocol::Agent>,
    pub updates: mpsc::Receiver<SessionNotification>,
}

/// Assemble the agent's selection arguments. Pure so the arg shape is
/// testable without spawning. Returns ONLY the flags — the caller's
/// `agent_bin` string already carries the subcommand, and the SDK's
/// `.args()` appends (mirrors `buran-tui`'s `serve_args` rule: a "serve"
/// prefix here would spawn `buran serve serve --resume ...`).
///
/// The working directory is NOT passed on the command line: `buran
/// serve` has no `--cwd` flag (the agent's session cwd comes from the
/// ACP `session/new` params the hub sends after the handshake, and
/// `Config::load` resolves against the process cwd the child inherits),
/// so only resume/fork selection goes on the command line. `cwd` stays
/// in the signature for the tests that pin the arg shape.
pub fn agent_args(_cwd: &std::path::Path, resume: Option<&str>) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(id) = resume {
        args.push("--resume".into());
        args.push(id.to_string());
    }
    args
}

/// Spawn `agent_bin` (shell-split), initialize with hub capabilities, and
/// open a fresh session in `cwd` (or resume `resume`). The ready-slot
/// pattern from `buran-tui` guarantees an early child crash surfaces here
/// as an error rather than a hang.
pub async fn spawn_agent(
    cwd: &std::path::Path,
    resume: Option<&str>,
    agent_bin: &str,
    delegator: &crate::capabilities::Delegator,
    bundled_fs_fallback: bool,
) -> Result<AgentProcess, AgentError> {
    // Own everything the parked connection task captures: the task
    // outlives this call's borrows (`'static` spawn requirement).
    let cwd = cwd.to_path_buf();
    let agent_bin = agent_bin.to_string();
    let resume = resume.map(str::to_string);
    // Snapshot the advertisement decisions before spawning: the spawned
    // task is 'static and cannot borrow the caller's delegator.
    let advertised = if bundled_fs_fallback && !delegator.has_fs_delegate() {
        // No fs delegate and the bundled fallback is on: the agent serves
        // fs itself from its bundled MCP server (ADR-0005), so the hub
        // still declares fs; terminal stays honest (no fallback).
        crate::capabilities::advertise(&crate::capabilities::Delegator::fs_fallback())
    } else {
        crate::capabilities::advertise(delegator)
    };
    let (update_tx, update_rx) = mpsc::channel::<SessionNotification>(256);
    let tx_chunk = update_tx.clone();
    // The `connect_with` main_fn parks for the whole session, so the whole
    // builder chain runs in a background task and we learn the outcome via
    // this take-once slot (first send wins; both the main_fn and the task
    // wrapper report).
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<
        Result<ConnectionTo<agent_client_protocol::Agent>, String>,
    >();
    let main_fn_slot: ReadySlot = std::sync::Arc::new(std::sync::Mutex::new(Some(ready_tx)));
    let wrapper_slot: ReadySlot = main_fn_slot.clone();

    let agent = AcpAgent::new(
        AcpAgent::from_str(&agent_bin)
            .map_err(|source| AgentError::Spawn {
                command: Box::new(agent_bin.clone()),
                source: Box::new(source),
            })?
            .into_config()
            .args(agent_args(&cwd, resume.as_deref())),
    );

    tokio::spawn(async move {
        let report = |error: String| {
            if let Some(tx) = wrapper_slot.lock().unwrap().take() {
                let _ = tx.send(Err(error));
            }
        };
        let result = Client
            .v1()
            .name("buran-hub")
            .on_receive_notification(
                async move |notification: SessionNotification, _cx| {
                    // A closed sink only means the owner stopped reading;
                    // dropping the update is correct there.
                    let _ = tx_chunk.send(notification).await;
                    Ok(())
                },
                on_receive_notification!(),
            )
            .connect_with(
                agent,
                |connection: ConnectionTo<agent_client_protocol::Agent>| async move {
                    // initialize MUST come first (SDK initialization guard).
                    let init = InitializeRequest::new(ProtocolVersion::V1)
                        .client_capabilities(advertised.clone());
                    connection.send_request(init).block_task().await?;

                    let request = NewSessionRequest::new(cwd.to_path_buf());
                    connection.send_request(request).block_task().await?;

                    if let Some(tx) = main_fn_slot.lock().unwrap().take() {
                        let _ = tx.send(Ok(connection.clone()));
                    }

                    // Park until the child exits: returning tears the
                    // connection down mid-session (Task 9 ruling, mirrored).
                    let _ = connection.incoming_closed().await;
                    Ok(())
                },
            )
            .await;

        // A failed connect (early crash, handshake refusal) must reach the
        // awaiting `spawn_agent`; a no-op when the main_fn already reported.
        if let Err(error) = result {
            report(error.to_string());
        }
    });

    let outcome = tokio::time::timeout(HANDSHAKE_TIMEOUT, ready_rx)
        .await
        .map_err(|_| AgentError::Timeout)?
        .map_err(|_| AgentError::Handshake("connection dropped before ready".into()))?;

    let connection = outcome.map_err(AgentError::Handshake)?;

    Ok(AgentProcess {
        connection,
        updates: update_rx,
    })
}

/// Spawn from a registry entry: the entry's `agent_bin` (shell-split; a
/// `serve` subcommand inside the string is the owner's contract — the
/// SDK's `args()` APPENDS, so `agent_args` must not repeat it) plus its
/// cwd. `resume` is the hub session id: the fresh child replays the
/// stored ATIF transcript on `session/load` (Task 9 resurrection).
pub async fn spawn_process(
    entry: &crate::registry::SessionEntry,
    delegator: &crate::capabilities::Delegator,
    bundled_fs_fallback: bool,
) -> Result<std::sync::Arc<ProcessLink>, AgentError> {
    let cwd = std::path::PathBuf::from(&entry.cwd);
    let process = spawn_agent(
        &cwd,
        Some(&entry.id),
        &entry.agent_bin,
        delegator,
        bundled_fs_fallback,
    )
    .await?;
    Ok(std::sync::Arc::new(ProcessLink::new(process)))
}

/// The mux-facing adapter over a real spawned [`AgentProcess`]: typed ACP
/// requests in, JSON envelopes out (the update pump serializes
/// notifications), so the mux stays transport-agnostic.
pub struct ProcessLink {
    connection: ConnectionTo<agent_client_protocol::Agent>,
    updates: StdMutex<Option<mpsc::Receiver<SessionNotification>>>,
}

impl ProcessLink {
    fn new(process: AgentProcess) -> Self {
        Self {
            connection: process.connection,
            updates: StdMutex::new(Some(process.updates)),
        }
    }
}

impl crate::session_mux::AgentLink for ProcessLink {
    fn prompt(
        &self,
        session_id: String,
        blocks: Vec<serde_json::Value>,
    ) -> crate::session_mux::BoxedAgentFuture<Result<serde_json::Value, String>> {
        let connection = self.connection.clone();
        Box::pin(async move {
            // Blocks arrive as loose JSON; v1 prompts are text-content
            // blocks, so re-shape with the typed constructor where the
            // shape matches and pass anything else through raw (a
            // non-text block would have been rejected upstream).
            let prompt = blocks
                .into_iter()
                .map(serde_json::from_value::<ContentBlock>)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("malformed prompt block: {e}"))?;
            let response = connection
                .send_request(PromptRequest::new(SessionId::new(session_id), prompt))
                .block_task()
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(&response).map_err(|e| e.to_string())
        })
    }

    fn request_permission(
        &self,
        session_id: String,
        params: crate::session_mux::PermissionRequestParams,
        outcome: serde_json::Value,
    ) -> crate::session_mux::BoxedAgentFuture<Result<serde_json::Value, String>> {
        let connection = self.connection.clone();
        Box::pin(async move {
            // The hub broadcast a normalized question; answer it with the
            // typed request carrying the winning outcome as its option.
            let tool_call = serde_json::from_value::<ToolCallUpdate>(params.request.clone())
                .map_err(|e| format!("malformed tool call: {e}"))?;
            let options = serde_json::from_value::<Vec<PermissionOption>>(
                outcome.get("options").cloned().unwrap_or_default(),
            )
            .map_err(|e| format!("malformed permission options: {e}"))?;
            let request =
                RequestPermissionRequest::new(SessionId::new(session_id), tool_call, options);
            let response = connection
                .send_request(request)
                .block_task()
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(&response).map_err(|e| e.to_string())
        })
    }

    fn take_updates(&self) -> Option<mpsc::Receiver<serde_json::Value>> {
        let mut rx = self.updates.lock().expect("updates lock").take()?;
        let (tx, out) = mpsc::channel(256);
        tokio::spawn(async move {
            while let Some(notification) = rx.recv().await {
                // A serialize failure drops one update rather than
                // killing the pump; a closed sink means the owner
                // stopped reading (pump replaced after a load) — stop.
                match serde_json::to_value(&notification) {
                    Ok(value) => {
                        if tx.send(value).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => continue,
                }
            }
        });
        Some(out)
    }

    fn cancel(
        &self,
        session_id: String,
    ) -> crate::session_mux::BoxedAgentFuture<Result<(), String>> {
        let connection = self.connection.clone();
        Box::pin(async move {
            connection
                .send_notification(CancelNotification::new(SessionId::new(session_id)))
                .map_err(|e| e.to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_args_shape() {
        let args = agent_args(std::path::Path::new("/tmp/proj"), Some("abc"));
        assert_eq!(args, vec!["--resume", "abc"]);
        assert_eq!(
            agent_args(std::path::Path::new("/p"), None),
            Vec::<String>::new()
        );
    }

    /// Fake agent (mirrors `buran-tui/tests/client_vs_fake_agent.rs`):
    /// answers `initialize` and `session/new` with canned JSON. Exercises
    /// the spawn + handshake path without the real `buran` binary.
    fn fake_agent_script() -> String {
        r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":"\([^"]*\)".*/\1/')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"sessionId":"fake-session-1"}}\n' "$id"
      ;;
  esac
done
"#
        .to_string()
    }

    fn shell_quote(script: &str) -> String {
        format!("'{}'", script.replace('\'', r#"'\''"#))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn spawn_initializes_against_stub() {
        let cmd = format!("bash -c {}", shell_quote(&fake_agent_script()));
        let result = spawn_agent(
            std::path::Path::new("/tmp"),
            None,
            &cmd,
            &crate::capabilities::Delegator::new(),
            false,
        )
        .await;
        assert!(
            result.is_ok(),
            "spawn + initialize + session/new should succeed: {result:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn early_crash_surfaces_as_error() {
        // `false` exits immediately with status 1: the handshake can never
        // complete, so spawn must fail loudly instead of hanging.
        let result = spawn_agent(
            std::path::Path::new("/tmp"),
            None,
            "false",
            &crate::capabilities::Delegator::new(),
            false,
        )
        .await;
        assert!(matches!(
            result,
            Err(AgentError::Handshake(_)) | Err(AgentError::Spawn { .. })
        ));
    }
}
