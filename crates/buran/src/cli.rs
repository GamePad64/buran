//! The monolith's clap surface (`buran`, ADR 0022). Lives in the lib so
//! integration tests can parse the real grammar headlessly.

use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "buran",
    about = "Lightweight ACP agent harness: one binary, zero built-in tools, everything via MCP",
    version
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run the headless ACP agent server on stdio (default)
    Serve {
        /// Resume a stored session: an id, or "latest". Bare `--resume`
        /// means "latest".
        #[arg(
            long,
            default_missing_value = "latest",
            require_equals = false,
            num_args = 0..=1
        )]
        resume: Option<String>,
        /// Fork a stored session (copy-on-start) and resume the fork.
        /// Conflicts with `--resume` (they are two spellings of "which
        /// conversation to attach to").
        #[arg(long, conflicts_with = "resume")]
        fork: Option<String>,
        /// Serve ACP over HTTP/1.1 + WebSocket on this address instead
        /// of stdio (ADR 0010): `--listen 127.0.0.1:8080`. Bind is the
        /// caller's business: loopback by default, a reverse proxy owns
        /// TLS/auth beyond it. Without the flag, stdio.
        #[arg(long)]
        listen: Option<std::net::SocketAddr>,
        /// Marks this server as a SUBAGENT (ADR 0011): the `subagents`
        /// MCP entry is filtered from the config (depth ≤ 2 — a child
        /// cannot spawn children), and the transcript is marked
        /// `subagent_of` the parent session. Set by `buran subagents`,
        /// not by humans.
        #[arg(long)]
        subagent: bool,
        /// Parent session id for `subagent_of` marking (ADR 0011). Set
        /// by `buran subagents` alongside --subagent, not by humans.
        #[arg(long)]
        subagent_of: Option<String>,
        /// Child provider override from `[subagents].provider` (ADR 0011):
        /// base_url, model, api_key_env — set by `buran subagents`.
        #[arg(long)]
        subagent_provider: Option<String>,
    },
    /// Probe config and MCP servers, offer ACT on first run
    Doctor {
        /// Write the ACT filesystem server into the global config.toml
        /// ([mcp_servers] section) instead of only printing the snippet.
        /// Comment- and format-preserving (toml_edit).
        #[arg(long)]
        add_act: bool,
    },
    /// Run the delegation MCP server (ADR 0011): spawn/wait for child
    /// buran agents. Registered as an MCP server in .mcp.json.
    Subagents,
    /// Introspect configured MCP servers
    Mcp {
        #[command(subcommand)]
        cmd: McpCommand,
    },
    /// Manage stored sessions
    Sessions {
        #[command(subcommand)]
        cmd: SessionsCommand,
    },
    /// The TUI client (today's `buran-tui` binary, folded into the
    /// monolith by ADR 0022)
    Tui(TuiArgs),
}

#[derive(clap::Args, Debug)]
pub struct TuiArgs {
    /// Hub socket path override. Given: attach to that hub instead of
    /// spawning one.
    ///
    /// Note: attach mode cannot open new/resumed sessions yet (external
    /// hubs speak the socket dialect, not HTTP).
    #[arg(long)]
    pub hub: Option<std::path::PathBuf>,
    /// Resume a stored session: an id, or "latest"; bare `--resume`
    /// means "latest". Opens as the focused tab.
    #[arg(
        long,
        default_missing_value = "latest",
        require_equals = false,
        num_args = 0..=1
    )]
    pub resume: Option<String>,
    /// Fork a stored session (copy-on-start) and resume the fork.
    /// Conflicts with `--resume`. NOT supported over the hub v1 dialect
    /// (documented loss: resumes the source, note in the transcript).
    #[arg(long, conflicts_with = "resume")]
    pub fork: Option<String>,
    /// Agent command to spawn (multi mode spawns the hub with it).
    /// Since the binary consolidation (ADR 0022) the ACP serve surface
    /// is the `buran-agent` binary.
    #[arg(long, default_value = "buran-agent serve")]
    pub agent: String,
}

#[derive(Subcommand, Debug)]
pub enum McpCommand {
    /// List MCP servers from config and .mcp.json
    List,
}

#[derive(Subcommand, Debug)]
pub enum SessionsCommand {
    /// List stored sessions (oldest first)
    List,
    /// Delete a stored session by id
    Rm { id: String },
    /// Export a session as a consolidated ATIF trajectories document
    Export {
        id: String,
        /// Output path (default: <id>.atif.jsonl in the cwd)
        out: Option<String>,
    },
}
