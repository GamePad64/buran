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
use std::sync::Arc;
use std::time::Duration;

use std::sync::Mutex as StdMutex;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, CreateTerminalRequest, CreateTerminalResponse,
    InitializeRequest, NewSessionRequest, PromptRequest, PromptResponse, ReadTextFileRequest,
    ReadTextFileResponse, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionId, SessionNotification,
    WriteTextFileRequest, WriteTextFileResponse,
};
use agent_client_protocol::{AcpAgent, Client, on_receive_notification, on_receive_request};
use tokio::sync::mpsc;

use crate::session_mux::SessionMux;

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
                Result<(ConnectionTo<agent_client_protocol::Agent>, String), String>,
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
    /// The agent's own ACP session id (its transcript uuidv7). The hub
    /// addresses sessions by ITS ids, so every request is translated
    /// hub→agent and every notification agent→hub (see `ProcessLink`).
    pub agent_session_id: String,
}

/// Translate a winning subscriber outcome (the TUI reply worker's wire
/// shape: `{optionId, kind}`, or `{kind: "cancel"}`) into the typed ACP
/// response the agent expects.
fn outcome_response(outcome: &serde_json::Value) -> RequestPermissionResponse {
    match outcome.get("optionId").and_then(|o| o.as_str()) {
        Some(option_id) => RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
            SelectedPermissionOutcome::new(
                agent_client_protocol::v1::schema::PermissionOptionId::new(option_id),
            ),
        )),
        // No option id (cancel, error marker, or a foreign shape): the
        // agent-side contract (buran's permissions.rs) treats anything
        // but a Selected outcome as deny — honest default.
        None => cancelled_response(),
    }
}

/// The deny/cancel response (subscriber never answered, or the outcome
/// carried no selectable option).
fn cancelled_response() -> RequestPermissionResponse {
    RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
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
pub fn agent_args(
    _cwd: &std::path::Path,
    resume: Option<&str>,
    subagent_of: Option<&str>,
) -> Vec<String> {
    agent_args_with_fork(_cwd, resume, None, subagent_of)
}

/// `agent_args` with a fork target (`--fork <source id>`; conflicts with
/// `--resume` at the CLI level, so the pair is never both-`Some`).
pub fn agent_args_with_fork(
    _cwd: &std::path::Path,
    resume: Option<&str>,
    fork: Option<&str>,
    subagent_of: Option<&str>,
) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(id) = resume {
        args.push("--resume".into());
        args.push(id.to_string());
    }
    if let Some(id) = fork {
        args.push("--fork".into());
        args.push(id.to_string());
    }
    // Subagent lineage (final-fix C1): the CHILD writes its own
    // `subagent_of` head marker at `session/new` — the transcript is
    // born with the marker, so no post-handshake cross-process stamp
    // against the child's flock is ever needed. The flag doubles as the
    // depth guard: a `--subagent` child filters the subagents MCP entry
    // from its own config (depth <= 2), matching the pre-hub ADR 0011
    // behavior.
    if let Some(parent) = subagent_of {
        args.push("--subagent".into());
        args.push("--subagent-of".into());
        args.push(parent.to_string());
    }
    args
}

/// Spawn `agent_bin` (shell-split), initialize with hub capabilities, and
/// open a fresh session in `cwd` (or resume `resume`). The ready-slot
/// pattern from `buran-tui` guarantees an early child crash surfaces here
/// as an error rather than a hang.
// Eight params is the honest shape here: every field is an independent
// spawn dimension (cwd, resume, binary, capability plumbing x3, hub
// session id, subagent lineage). A config struct would just move the
// lint; the test callsites pass mostly-None tuples either way.
#[allow(clippy::too_many_arguments)]
pub async fn spawn_agent(
    cwd: &std::path::Path,
    resume: Option<&str>,
    agent_bin: &str,
    delegator: Arc<crate::capabilities::Delegator>,
    bundled_fs_fallback: bool,
    mux: Option<SessionMux>,
    hub_session_id: Option<String>,
    subagent_of: Option<&str>,
) -> Result<AgentProcess, AgentError> {
    spawn_agent_with_fork(
        cwd,
        resume,
        None,
        agent_bin,
        delegator,
        bundled_fs_fallback,
        mux,
        hub_session_id,
        subagent_of,
    )
    .await
}

/// `spawn_agent` with a fork target: the child runs `--fork <source id>`
/// and mints a fresh transcript with lineage (the source file is never
/// opened for writing).
#[allow(clippy::too_many_arguments)]
pub async fn spawn_agent_with_fork(
    cwd: &std::path::Path,
    resume: Option<&str>,
    fork: Option<&str>,
    agent_bin: &str,
    delegator: Arc<crate::capabilities::Delegator>,
    bundled_fs_fallback: bool,
    mux: Option<SessionMux>,
    hub_session_id: Option<String>,
    subagent_of: Option<&str>,
) -> Result<AgentProcess, AgentError> {
    // Own everything the parked connection task captures: the task
    // outlives this call's borrows (`'static` spawn requirement).
    let cwd = cwd.to_path_buf();
    let agent_bin = agent_bin.to_string();
    let resume = resume.map(str::to_string);
    let fork = fork.map(str::to_string);
    // Snapshot the advertisement decisions before spawning: the spawned
    // task is 'static and cannot borrow the caller's delegator.
    let advertised = if bundled_fs_fallback && !delegator.has_fs_delegate() {
        // No fs delegate and the bundled fallback is on: the agent serves
        // fs itself from its bundled MCP server (ADR-0005), so the hub
        // still declares fs; terminal stays honest (no fallback).
        crate::capabilities::advertise(&crate::capabilities::Delegator::fs_fallback())
    } else {
        crate::capabilities::advertise(&delegator)
    };
    let (update_tx, update_rx) = mpsc::channel::<SessionNotification>(256);
    let tx_chunk = update_tx.clone();
    // The `connect_with` main_fn parks for the whole session, so the whole
    // builder chain runs in a background task and we learn the outcome via
    // this take-once slot (first send wins; both the main_fn and the task
    // wrapper report).
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<
        Result<(ConnectionTo<agent_client_protocol::Agent>, String), String>,
    >();
    let main_fn_slot: ReadySlot = std::sync::Arc::new(std::sync::Mutex::new(Some(ready_tx)));
    let wrapper_slot: ReadySlot = main_fn_slot.clone();
    // B1 inbound-request routing state: without a mux (the unit tests'
    // spawn path) the permission handler denies honestly instead of
    // hanging the agent mid-turn; the delegator stays bound in every
    // configuration (a no-delegate chain answers `NoDelegate`).
    let mux_for_perm = mux;
    let hub_session_for_perm = hub_session_id.clone();
    let (fs_read_id, fs_write_id, fs_term_id) = (
        hub_session_id.clone(),
        hub_session_id.clone(),
        hub_session_id,
    );
    let (del_read, del_write, del_term) =
        (Arc::clone(&delegator), Arc::clone(&delegator), delegator);
    // The caller-identity claim (final-fix I2a): the HUB is the
    // authority — it owns the spawn, so IT exports the hub session id
    // into the child's environment. The child's `.mcp.json` facade
    // process inherits it and claims it back over
    // `_buran/subagentsAttach` (validated hub-side against the registry
    // — the claim is a claim, not the authority). No ADR 0011-style
    // cross-process env write: nothing mutates a foreign environ.
    let hub_session_env = hub_session_for_perm.clone();

    let mut agent_config = AcpAgent::from_str(&agent_bin)
        .map_err(|source| AgentError::Spawn {
            command: Box::new(agent_bin.clone()),
            source: Box::new(source),
        })?
        .into_config()
        .args(agent_args_with_fork(
            &cwd,
            resume.as_deref(),
            fork.as_deref(),
            subagent_of,
        ));
    if let Some(hub_id) = &hub_session_env {
        agent_config = agent_config.env("BURAN_SESSION_ID", hub_id);
    }
    let agent = AcpAgent::new(agent_config);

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
            // B1: the AGENT's inbound ACP requests now have handlers. In
            // ACP these flow agent→client — the previous code had the
            // polarity inverted (it SENT a permission request TO the
            // agent), so a buran agent asking `session/request_permission`
            // hung forever. Correlation: the hub mints its own request id
            // for the mux broadcast (invariant M-2) while the agent's wire
            // request id rides `PermissionRequestParams::agent_request_id`
            // so the winning reply answers THIS JSON-RPC request.
            .on_receive_request_from(
                agent_client_protocol::Agent,
                async move |request: RequestPermissionRequest, responder, _cx| {
                    let agent_request_id = match responder.raw_id() {
                        agent_client_protocol::RawJsonRpcId::Number(n) => *n,
                        agent_client_protocol::RawJsonRpcId::Str(s) => {
                            s.parse().unwrap_or_default()
                        }
                        agent_client_protocol::RawJsonRpcId::Null => 0,
                    };
                    match (mux_for_perm.as_ref(), hub_session_for_perm.as_deref()) {
                        // Route into the mux: broadcast to subscribers,
                        // first reply wins. The winning outcome carries
                        // `optionId` + `kind` (the TUI reply worker's
                        // shape); translate it into the typed response.
                        (Some(mux), Some(hub_session)) => {
                            match mux
                                .agent_request_permission(
                                    hub_session,
                                    request.clone(),
                                    agent_request_id,
                                )
                                .await
                            {
                                Ok((outcome, _)) => {
                                    responder.respond(outcome_response(&outcome))?;
                                }
                                Err(error) => {
                                    // No subscriber answered (or the mux
                                    // failed): deny honestly rather than
                                    // hang the agent's turn.
                                    responder.respond(cancelled_response())?;
                                    tracing::debug!(session = %request.session_id.0, error = %error, "permission broadcast failed; denied");
                                }
                            }
                        }
                        // No mux / no hub session id (bare spawn tests):
                        // an unanswerable advertisement would hang the
                        // agent — answer cancelled.
                        _ => {
                            responder.respond(cancelled_response())?;
                        }
                    }
                    Ok(())
                },
                on_receive_request!(),
            )
            // B1: fs/terminal requests route into the [`Delegator`] —
            // the same chain (owner first, then longest-connected
            // capable subscriber) the capability advertisement promised
            // the agent. `hub_session_id` is the delegation params'
            // session id (clients key their fs answers on it); without
            // it the chain still resolves, just with an empty marker.
            .on_receive_request_from(
                agent_client_protocol::Agent,
                async move |request: ReadTextFileRequest, responder, _cx| {
                    let path = request.path.display().to_string();
                    let session_marker =
                        fs_read_id.clone().unwrap_or_default();
                    match del_read.fs_read(&session_marker, &path).await {
                        Ok(content) => {
                            responder.respond(ReadTextFileResponse::new(content))?;
                        }
                        Err(error) => {
                            responder.respond_with_internal_error(error.to_string())?;
                        }
                    }
                    Ok(())
                },
                on_receive_request!(),
            )
            .on_receive_request_from(
                agent_client_protocol::Agent,
                async move |request: WriteTextFileRequest, responder, _cx| {
                    let path = request.path.display().to_string();
                    let session_marker =
                        fs_write_id.clone().unwrap_or_default();
                    match del_write.fs_write(&session_marker, &path, &request.content).await {
                        Ok(()) => {
                            responder.respond(WriteTextFileResponse::default())?;
                        }
                        Err(error) => {
                            responder.respond_with_internal_error(error.to_string())?;
                        }
                    }
                    Ok(())
                },
                on_receive_request!(),
            )
            .on_receive_request_from(
                agent_client_protocol::Agent,
                async move |request: CreateTerminalRequest, responder, _cx| {
                    let session_marker =
                        fs_term_id.clone().unwrap_or_default();
                    match del_term
                        .terminal_create(&session_marker, &request.command)
                        .await
                    {
                        Ok(output) => {
                            responder.respond(CreateTerminalResponse::new(
                                agent_client_protocol::v1::schema::TerminalId::new(output),
                            ))?;
                        }
                        Err(error) => {
                            responder.respond_with_internal_error(error.to_string())?;
                        }
                    }
                    Ok(())
                },
                on_receive_request!(),
            )
            .connect_with(
                agent,
                |connection: ConnectionTo<agent_client_protocol::Agent>| async move {
                    // initialize MUST come first (SDK initialization guard).
                    let init = InitializeRequest::new(ProtocolVersion::V1)
                        .client_capabilities(advertised.clone());
                    connection.send_request(init).block_task().await?;

                    // The agent MINTS its own session id (its transcript
                    // uuidv7); the hub's session id is a DIFFERENT
                    // namespace. Capture the agent's id at handshake so
                    // ProcessLink can translate hub→agent on requests and
                    // agent→hub on notifications.
                    let request = NewSessionRequest::new(cwd.to_path_buf());
                    let new_session = connection.send_request(request).block_task().await?;
                    let agent_session = new_session.session_id.0.to_string();

                    if let Some(tx) = main_fn_slot.lock().unwrap().take() {
                        let _ = tx.send(Ok((connection.clone(), agent_session)));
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

    let (connection, agent_session_id) = outcome.map_err(AgentError::Handshake)?;

    Ok(AgentProcess {
        connection,
        updates: update_rx,
        agent_session_id,
    })
}

/// Spawn from a registry entry: the entry's `agent_bin` (shell-split; a
/// `serve` subcommand inside the string is the owner's contract — the
/// SDK's `args()` APPENDS, so `agent_args` must not repeat it) plus its
/// cwd. `resume` is the hub session id: the fresh child replays the
/// stored ATIF transcript on `session/load` (Task 9 resurrection).
/// `resume = None` is the FRESH-SESSION spawn (Task 13): `session/new`
/// starts the child without `--resume` — the transcript does not exist
/// yet, and the child mints its own at its `session/new` handshake.
pub async fn spawn_process(
    entry: &crate::registry::SessionEntry,
    delegator: Arc<crate::capabilities::Delegator>,
    bundled_fs_fallback: bool,
    mux: SessionMux,
    death: Option<tokio::sync::broadcast::Sender<String>>,
) -> Result<std::sync::Arc<ProcessLink>, AgentError> {
    spawn_process_with(
        entry,
        delegator,
        bundled_fs_fallback,
        Some(&entry.id),
        mux,
        death,
        None,
    )
    .await
}

/// `spawn_process` with an explicit resume choice (the fresh-session
/// spawn passes `None`).
pub async fn spawn_process_with(
    entry: &crate::registry::SessionEntry,
    delegator: Arc<crate::capabilities::Delegator>,
    bundled_fs_fallback: bool,
    resume: Option<&str>,
    mux: SessionMux,
    death: Option<tokio::sync::broadcast::Sender<String>>,
    // `Some(parent)` spawns the child as a SUBAGENT: the child marks its
    // own transcript head at `session/new` (the birth-time stamp) and
    // filters the subagents entry from its config (depth <= 2).
    subagent_of: Option<&str>,
) -> Result<std::sync::Arc<ProcessLink>, AgentError> {
    spawn_process_fork(
        entry,
        delegator,
        bundled_fs_fallback,
        resume,
        None,
        mux,
        death,
        subagent_of,
    )
    .await
}

/// `spawn_process_with` with a fork target: the child runs
/// `--fork <source id>` and mints a fresh transcript (the `entry.id`
/// must already be the fork's OWN hub session id; `fork` is the source
/// transcript id).
#[allow(clippy::too_many_arguments)]
pub async fn spawn_process_fork(
    entry: &crate::registry::SessionEntry,
    delegator: Arc<crate::capabilities::Delegator>,
    bundled_fs_fallback: bool,
    resume: Option<&str>,
    fork: Option<&str>,
    mux: SessionMux,
    death: Option<tokio::sync::broadcast::Sender<String>>,
    subagent_of: Option<&str>,
) -> Result<std::sync::Arc<ProcessLink>, AgentError> {
    let cwd = std::path::PathBuf::from(&entry.cwd);
    let process = spawn_agent_with_fork(
        &cwd,
        resume,
        fork,
        &entry.agent_bin,
        Arc::clone(&delegator),
        bundled_fs_fallback,
        Some(mux),
        Some(entry.id.clone()),
        subagent_of,
    )
    .await?;
    // Child-death watcher (Task 13): the SDK publishes every
    // termination (crash, clean EOF, kill) on `terminated()`. Announcing
    // through the mux's death channel is what lets the hub flip the
    // registry to Dead and free the session for `session/load` WITHOUT
    // a prompt having to fail first — the spec's "killing an agent
    // process produces a Dead entry" verbatim.
    if let Some(death) = death {
        let watcher = process.connection.clone();
        let hub_session_id = entry.id.clone();
        tokio::spawn(async move {
            let termination = watcher.terminated().await;
            tracing::debug!(session_id = %hub_session_id, ?termination, "agent death watcher fired");
            let _ = death.send(hub_session_id);
        });
    }
    Ok(std::sync::Arc::new(ProcessLink::with_hub_session(
        process,
        entry.id.clone(),
    )))
}

/// The mux-facing adapter over a real spawned [`AgentProcess`]: typed ACP
/// requests in, JSON envelopes out (the update pump serializes
/// notifications), so the mux stays transport-agnostic.
pub struct ProcessLink {
    connection: ConnectionTo<agent_client_protocol::Agent>,
    updates: StdMutex<Option<mpsc::Receiver<SessionNotification>>>,
    /// The agent's session id (fixed for the life of this child).
    agent_session_id: String,
    /// The hub-side session id this link serves (requests carry it; the
    /// update pump stamps it onto every rewritten notification).
    hub_session_id: String,
}

impl ProcessLink {
    /// The session id on the WIRE (hub session → agent session): the
    /// child only knows its own transcript id; the hub id exists only in
    /// the hub's maps.
    fn wire_session(&self, _hub_session_id: &str) -> String {
        self.agent_session_id.clone()
    }

    /// The child's transcript id — the `--resume` anchor for a
    /// resurrect after this child dies.
    pub fn agent_session_id(&self) -> &str {
        &self.agent_session_id
    }
}

impl ProcessLink {
    /// The production constructor: carries the HUB session id this link
    /// serves, so the update pump can rewrite the agent's notifications
    /// (which carry the AGENT's session id) back into the hub namespace
    /// the clients subscribed under.
    pub fn with_hub_session(process: AgentProcess, hub_session_id: String) -> Self {
        Self {
            connection: process.connection,
            updates: StdMutex::new(Some(process.updates)),
            agent_session_id: process.agent_session_id,
            hub_session_id,
        }
    }
}

impl crate::session_mux::AgentLink for ProcessLink {
    fn prompt(
        &self,
        session_id: String,
        blocks: Vec<ContentBlock>,
    ) -> crate::session_mux::BoxedAgentFuture<Result<PromptResponse, String>> {
        let connection = self.connection.clone();
        // Hub id in, AGENT id on the wire (the child only knows its own).
        let session_id = self.wire_session(&session_id);
        Box::pin(async move {
            let response = connection
                .send_request(PromptRequest::new(SessionId::new(session_id), blocks))
                .block_task()
                .await
                .map_err(|e| e.to_string())?;
            Ok(response)
        })
    }

    fn take_updates(&self) -> Option<mpsc::Receiver<SessionNotification>> {
        let mut rx = self.updates.lock().expect("updates lock").take()?;
        let (tx, out) = mpsc::channel(256);
        // Namespace translation (Task 13): the agent signs every
        // notification with ITS session id; subscribers filter by the
        // HUB id. Rewrite `sessionId` — one fixed mapping per link.
        let hub_session_id = self.hub_session_id.clone();
        tokio::spawn(async move {
            while let Some(mut notification) = rx.recv().await {
                notification.session_id = SessionId::new(hub_session_id.clone());
                if tx.send(notification).await.is_err() {
                    // A closed sink means the owner stopped reading
                    // (pump replaced after a load) — stop.
                    break;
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
        let session_id = self.wire_session(&session_id);
        Box::pin(async move {
            connection
                .send_notification(CancelNotification::new(SessionId::new(session_id)))
                .map_err(|e| e.to_string())
        })
    }

    fn forward_method(
        &self,
        method: &str,
        params: &serde_json::Value,
    ) -> crate::session_mux::BoxedAgentFuture<Result<(), String>> {
        let connection = self.connection.clone();
        let method = method.to_string();
        let params = params.clone();
        Box::pin(async move {
            // Untyped round-trip: the SDK's raw request carries any
            // method; the agent's typed handlers answer
            // `session/set_mode` (the v1 dialect has no
            // `session/set_model` request type — buran extension — so an
            // untyped forward is the only honest transport for it).
            let untyped = agent_client_protocol::UntypedMessage::new(&method, params)
                .map_err(|e| e.to_string())?;
            let response = connection
                .send_request(untyped)
                .block_task()
                .await
                .map_err(|e| e.to_string())?;
            drop(response);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_args_shape() {
        let args = agent_args(std::path::Path::new("/tmp/proj"), Some("abc"), None);
        assert_eq!(args, vec!["--resume", "abc"]);
        assert_eq!(
            agent_args(std::path::Path::new("/p"), None, None),
            Vec::<String>::new()
        );
        // Final-fix C1: a subagent spawn carries the lineage down to the
        // child, which stamps its own head at `session/new` (birth-time
        // mark) and filters the subagents entry (depth <= 2).
        assert_eq!(
            agent_args(std::path::Path::new("/p"), None, Some("parent-id")),
            vec!["--subagent", "--subagent-of", "parent-id"]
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
            std::sync::Arc::new(crate::capabilities::Delegator::new()),
            false,
            None,
            None,
            None,
        )
        .await;
        assert!(
            result.is_ok(),
            "spawn + initialize + session/new should succeed: {result:?}"
        );
    }

    /// A fake agent that, after the handshake, sends an INBOUND
    /// `fs/read_text_file` request (agent -> client) and exits after the
    /// answer arrives. Proves the B1 wiring end-to-end at handler level:
    /// the hub's registered handler answers via the Delegator (counted
    /// by the responder hit counter).
    fn fs_asking_agent_script() -> String {
        r#"
answer() {
  printf '{"jsonrpc":"2.0","id":"%s","result":%s}\n' "$1" "$2"
}
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":"\([^"]*\)".*/\1/')
  case "$line" in
    *'"method":"initialize"'*)
      answer "$id" '{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}'
      ;;
    *'"method":"session/new"'*)
      answer "$id" '{"sessionId":"fake-session-1"}'
      printf '{"jsonrpc":"2.0","id":"agent-q-1","method":"fs/read_text_file","params":{"sessionId":"hub-sess","path":"/tmp/delegated.txt"}}\n'
      ;;
    *'"id":"agent-q-1"'*)
      exit 0
      ;;
  esac
done
"#
        .to_string()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn agent_fs_read_is_answered_by_the_delegator() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let d = crate::capabilities::Delegator::new();
        let hits_for_resp = std::sync::Arc::clone(&hits);
        d.register_with_responder(
            "bundled-fs-fallback",
            crate::capabilities::ClientCaps {
                fs: true,
                terminal: false,
            },
            true,
            std::sync::Arc::new(move |_method: &str, params: &serde_json::Value| {
                hits_for_resp.fetch_add(1, Ordering::SeqCst);
                let path = params["path"].as_str().unwrap_or_default().to_string();
                Box::pin(async move { Ok(format!("contents-of {path}")) })
                    as std::pin::Pin<
                        Box<dyn std::future::Future<Output = Result<String, String>> + Send>,
                    >
            }),
        )
        .await;
        let cmd = format!("bash -c {}", shell_quote(&fs_asking_agent_script()));
        let result = spawn_agent(
            std::path::Path::new("/tmp"),
            None,
            &cmd,
            std::sync::Arc::new(d),
            false,
            None,
            Some("hub-sess".to_string()),
            None,
        )
        .await
        .expect("spawn succeeds");
        // Wait for the delegator hit (the agent exits after the answer).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while hits.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "delegator was never consulted"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        drop(result);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn early_crash_surfaces_as_error() {
        // `false` exits immediately with status 1: the handshake can never
        // complete, so spawn must fail loudly instead of hanging.
        let result = spawn_agent(
            std::path::Path::new("/tmp"),
            None,
            "false",
            std::sync::Arc::new(crate::capabilities::Delegator::new()),
            false,
            None,
            None,
            None,
        )
        .await;
        assert!(matches!(
            result,
            Err(AgentError::Handshake(_)) | Err(AgentError::Spawn { .. })
        ));
    }
}
