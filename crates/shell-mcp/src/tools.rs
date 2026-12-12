//! MCP tools layer: `run_command`, `write_stdin`, `check_status`, `kill`.
//!
//! Exposed via rmcp's `#[tool_router]` + `#[tool_handler]` pattern: the
//! router is stored on the handler struct (the generated `tool_router()`
//! is only a constructor), which is why `new()` initializes the field.

use std::path::PathBuf;
use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ServerConfig;
use rmcp::{ErrorData as McpError, ServerHandler, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};

use crate::limits::Limits;
use crate::proc_table::{OutputDelta, ProcError, ProcTable};

fn tool_error(err: ProcError) -> McpError {
    let msg = err.to_string();
    match err {
        // Caller-supplied pid / closed stdin are bad input; everything else
        // (spawn failure, shell resolution, kill I/O) is a server-side fault.
        ProcError::UnknownPid(_) | ProcError::StdinClosed(_) | ProcError::NotRunning(_) => {
            McpError::invalid_params(msg, None)
        }
        ProcError::Io(_) => McpError::internal_error(msg, None),
    }
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct RunResult {
    pub pid: u32,
    pub exit_code: Option<i32>,
    pub running: bool,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub duration_ms: u64,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct StdinResult {
    pub ok: bool,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct KillResult {
    pub killed: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RunCommandParams {
    /// Shell command line, executed via `$SHELL -c`.
    pub command: String,
    /// Working directory for the command.
    pub cwd: Option<String>,
    /// Per-call timeout in milliseconds; clamped to the server cap.
    pub timeout_ms: Option<u64>,
    /// Per-call cap on the returned payload, in bytes; clamped to the server
    /// cap. If stdout+stderr exceed it, both are truncated to the cap (at a
    /// UTF-8 boundary) and `truncated` is set. The in-process buffers stay
    /// bounded by the spawn-time global cap regardless.
    pub max_output_bytes: Option<u64>,
}

/// Clamp a per-call value to the server cap, per the brief ("clamp per-call
/// limits to `Limits` caps").
fn clamp(value: u64, cap: u64) -> u64 {
    value.min(cap)
}

/// Enforce the per-call payload cap: cut both strings at `cap` bytes on a
/// UTF-8 char boundary. Returns true if anything was cut.
fn truncate_pair(stdout: &mut String, stderr: &mut String, cap: u64) -> bool {
    let mut truncated = false;
    for s in [stdout, stderr] {
        if s.len() as u64 > cap {
            let mut end = cap as usize;
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            s.truncate(end);
            truncated = true;
        }
    }
    truncated
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WriteStdinParams {
    pub pid: u32,
    /// Data to write to the process's stdin.
    pub data: String,
    /// Close stdin after writing (signals EOF).
    pub close_stdin: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PidParams {
    pub pid: u32,
}

#[derive(Clone)]
pub struct ShellMcp {
    table: Arc<ProcTable>,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl ShellMcp {
    pub fn new(limits: Limits) -> Self {
        Self {
            table: Arc::new(ProcTable::new(limits)),
            tool_router: Self::tool_router(),
        }
    }

    /// Shared handle to the process table, for signal-time sweeps by the
    /// binary (must be cloned before `serve` consumes the handler).
    pub fn table(&self) -> Arc<ProcTable> {
        Arc::clone(&self.table)
    }

    #[tool(
        description = "Run a shell command, wait up to the timeout, return captured output. \
                          Per-call max_output_bytes truncates the returned payload (buffers are \
                          bounded by the server's global cap). \
                          When the request carries a progressToken, incremental stdout/stderr \
                          deltas are streamed via notifications/progress messages."
    )]
    async fn run_command(
        &self,
        Parameters(params): Parameters<RunCommandParams>,
        peer: rmcp::Peer<rmcp::RoleServer>,
        meta: rmcp::model::RequestMetaObject,
    ) -> Result<Json<RunResult>, McpError> {
        let limits = self.table.limits();
        let effective_timeout = clamp(
            params.timeout_ms.unwrap_or(limits.max_timeout_ms),
            limits.max_timeout_ms,
        );
        let effective_output = clamp(
            params.max_output_bytes.unwrap_or(limits.max_output_bytes),
            limits.max_output_bytes,
        );
        let cwd = params.cwd.as_deref().map(PathBuf::from);
        let progress_token = meta.get_progress_token();

        let started = tokio::time::Instant::now();
        let pid = self
            .table
            .spawn(&params.command, cwd.as_deref())
            .await
            .map_err(tool_error)?;

        // Collect output until exit or the effective timeout. Each new
        // delta is pushed to the client as a progress notification (when a
        // progressToken was supplied), so callers see output as it lands.
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut buffer_truncated = false;
        let mut final_delta: Option<OutputDelta> = None;
        let mut progress: f64 = 0.0;
        let wait = async {
            loop {
                let delta = self.table.take_new_output(pid).await.map_err(tool_error)?;
                stdout.push_str(&delta.stdout);
                stderr.push_str(&delta.stderr);
                buffer_truncated |= delta.truncated;
                if (!delta.stdout.is_empty() || !delta.stderr.is_empty())
                    && let Some(token) = &progress_token
                {
                    progress += 1.0;
                    let mut message = delta.stdout.clone();
                    message.push_str(&delta.stderr);
                    let mut notification =
                        rmcp::model::ProgressNotificationParam::new(token.clone(), progress);
                    notification.message = Some(message);
                    // Progress is best-effort: a failed push must not fail
                    // the tool call (the final result still carries the
                    // full output).
                    if let Err(error) = peer.notify_progress(notification).await {
                        tracing::warn!(%error, "progress notification failed");
                    }
                }
                if !delta.running {
                    final_delta = Some(delta);
                    break;
                }
            }
            Ok::<(), McpError>(())
        };
        let duration_ms = || started.elapsed().as_millis() as u64;
        match tokio::time::timeout(std::time::Duration::from_millis(effective_timeout), wait).await
        {
            Ok(Ok(())) => {
                let delta = final_delta.expect("wait loop guarantees a final non-running delta");
                let payload_truncated = truncate_pair(&mut stdout, &mut stderr, effective_output);
                Ok(Json(RunResult {
                    pid,
                    exit_code: delta.exit_code,
                    running: false,
                    stdout,
                    stderr,
                    truncated: buffer_truncated || payload_truncated,
                    duration_ms: duration_ms(),
                }))
            }
            Ok(Err(e)) => Err(e),
            Err(_elapsed) => {
                // Timed out: the process stays in the table and its output
                // remains queryable via check_status.
                let payload_truncated = truncate_pair(&mut stdout, &mut stderr, effective_output);
                Ok(Json(RunResult {
                    pid,
                    exit_code: None,
                    running: true,
                    stdout,
                    stderr,
                    truncated: buffer_truncated || payload_truncated,
                    duration_ms: duration_ms(),
                }))
            }
        }
    }

    #[tool(description = "Write data to a running command's stdin, optionally closing it")]
    async fn write_stdin(
        &self,
        Parameters(params): Parameters<WriteStdinParams>,
    ) -> Result<Json<StdinResult>, McpError> {
        self.table
            .write_stdin(
                params.pid,
                &params.data,
                params.close_stdin.unwrap_or(false),
            )
            .await
            .map_err(tool_error)?;
        Ok(Json(StdinResult { ok: true }))
    }

    #[tool(description = "Get the current output/status snapshot of a command by pid")]
    async fn check_status(
        &self,
        Parameters(params): Parameters<PidParams>,
    ) -> Result<Json<OutputDelta>, McpError> {
        self.table
            .peek_output(params.pid)
            .await
            .map_err(tool_error)
            .map(Json)
    }

    #[tool(description = "Terminate a running command by pid")]
    async fn kill(
        &self,
        Parameters(params): Parameters<PidParams>,
    ) -> Result<Json<KillResult>, McpError> {
        let killed = self.table.kill(params.pid).await.map_err(tool_error)?;
        Ok(Json(KillResult { killed }))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ShellMcp {
    fn get_info(&self) -> ServerConfig {
        // rmcp 3.x renamed ServerInfo to ServerConfig (a builder-style new()).
        ServerConfig::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build(),
        )
        .with_instructions(
            "Shell execution and process management. run_command returns a pid; \
             timed-out commands keep running and stay queryable via check_status.",
        )
    }
}
