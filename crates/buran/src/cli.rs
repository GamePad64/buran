//! The monolith's clap surface (`buran`, ADR 0022). Lives in the lib so
//! integration tests can parse the real grammar headlessly.

use clap::{Parser, Subcommand};

use crate as buran;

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
    /// Run the headless ACP agent server (requires --acp; bare `serve`
    /// is deprecated and behaves as --acp with a stderr hint)
    Serve(ServeArgs),
    /// Alias of `serve --acp` (ADR 0022): same handler, same flags.
    Agent(ServeArgs),
    /// Probe config and MCP servers, offer ACT on first run
    Doctor {
        /// Write the ACT filesystem server into the global config.toml
        /// ([mcp_servers] section) instead of only printing the snippet.
        /// Comment- and format-preserving (toml_edit).
        #[arg(long)]
        add_act: bool,
    },
    /// Subagents over the hub (ADR 0019): print the hub/config/child
    /// status, or `--serve` the delegation MCP facade on stdio (the
    /// process `.mcp.json` registers; the hub's engine, this CLI).
    /// Monolith-only: the thin agent carries no hub engine
    /// (agent_purity.rs) — the variant itself is cfg'd out there, so
    /// clap rejects the subcommand outright on a thin build (no pointer
    /// arm exists; the feature gate is the answer).
    ///
    /// Hidden: the visible form is `buran tool subagents` — bundled MCP
    /// servers live under `buran tool <name>`; this bare alias stays for
    /// existing configs/scripts.
    #[cfg(feature = "subagents")]
    #[command(hide = true)]
    Subagents {
        /// Serve the MCP-over-stdio facade instead of printing status.
        /// Requires the hub and the BURAN_SESSION_ID env claim (the hub exports
        /// it into spawned agent children; external registrations set it
        /// in the .mcp.json env block).
        #[arg(long)]
        serve: bool,
    },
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
    /// Attach this process's stdio to a hub's unix socket (the ACP
    /// stdio bridge; today's `buran-hub attach`, folded in by ADR 0022)
    Attach(AttachArgs),
    /// The session hub (today's `buran-hub` binary, folded in by ADR
    /// 0022): serve on a unix socket, attach (deprecated alias of
    /// `attach --acp`), or print/install the systemd unit.
    Hub(HubSub),
    /// The web UI server (today's `buran-webui` binary, folded in by
    /// ADR 0022): locate (or spawn) a hub, then serve the web shell.
    Webui(WebuiArgs),
    /// Tool servers bundled as subcommands (ADR 0022): `tool shell` IS
    /// the shell MCP server process — stdio JSON-RPC, no re-exec.
    Tool(ToolSub),
}

/// Flattened sub-args of `buran hub` (a Subcommand flattened into an
/// Args position: clap needs the wrapper to implement `Args`). Bare
/// `buran hub` (no subcommand) defaults to Serve — the deprecated
/// `buran-hub` binary defaulted to serve, and existing units/scripts
/// (and muscle memory) must survive the wrapper's retirement unchanged.
#[derive(clap::Args, Debug)]
pub struct HubSub {
    #[command(subcommand)]
    pub cmd: Option<HubCommand>,
}

#[derive(Subcommand, Debug)]
pub enum HubCommand {
    /// Serve the hub on a unix socket (default when no subcommand is
    /// given to `buran hub` at the clap level is not expressible here —
    /// this variant is explicit).
    Serve {
        /// Socket path (default: $XDG_RUNTIME_DIR/buran/hub.sock).
        #[arg(long)]
        socket: Option<std::path::PathBuf>,
        /// Announce this hub on connectome and accept remote sessions
        /// (prints the hub-link QR to stderr; the unix socket is
        /// unchanged). Requires a buran-hub build with the connectome
        /// feature.
        #[arg(long)]
        connectome: bool,
    },
    /// DEPRECATED alias of `attach --acp`: the same stdio↔socket bridge
    /// with a hint. One release cycle, then removed.
    Attach {
        /// Explicit socket path (bypasses the locator's candidate list).
        #[arg(long)]
        socket: Option<std::path::PathBuf>,
    },
    /// Print (or install) the systemd user unit for a long-lived hub.
    Install {
        /// Print the unit file to stdout instead of installing it.
        #[arg(long)]
        print: bool,
    },
}

#[derive(clap::Args, Debug)]
pub struct WebuiArgs {
    /// Hub socket path override (default: locator precedence).
    #[arg(long)]
    pub hub: Option<std::path::PathBuf>,
    /// HTTP listen address.
    #[arg(long, default_value = "127.0.0.1:8090")]
    pub listen: std::net::SocketAddr,
    /// Shared web token; auto-generated and printed on stderr for
    /// non-loopback binds when omitted.
    #[arg(long)]
    pub web_token: Option<String>,
}

/// Flattened sub-args of `buran tool` (see [`HubSub`]).
#[derive(clap::Args, Debug)]
pub struct ToolSub {
    #[command(subcommand)]
    pub cmd: ToolCommand,
}

#[derive(Subcommand, Debug)]
pub enum ToolCommand {
    /// The shell MCP-over-stdio server (≡ the `shell-mcp` binary): the
    /// subcommand IS the server process — it speaks MCP JSON-RPC on
    /// stdio until signaled. `.mcp.json` entry: `{"command": "buran",
    /// "args": ["tool", "shell"]}`.
    Shell {
        /// Maximum allowed per-call timeout in milliseconds.
        #[arg(long, default_value_t = 120_000)]
        max_timeout_ms: u64,
        /// Maximum captured output per call in bytes.
        #[arg(long, default_value_t = 262_144)]
        max_output_bytes: u64,
        /// Grace period in milliseconds before SIGKILL after a
        /// termination request.
        #[arg(long, default_value_t = 3_000)]
        kill_grace_ms: u64,
    },
    /// Subagents over the hub (ADR 0019): the same handler as the
    /// hidden bare `subagents` alias — status printout, or `--serve`
    /// the delegation MCP facade on stdio. The visible registration
    /// form for `.mcp.json`: `buran tool subagents --serve`.
    #[cfg(feature = "subagents")]
    Subagents {
        /// Serve the MCP-over-stdio facade instead of printing status.
        #[arg(long)]
        serve: bool,
    },
}

#[derive(clap::Args, Debug)]
pub struct ServeArgs {
    /// Dialect flag (required-visible this cycle): `serve --acp` runs
    /// the headless ACP agent. Bare `serve` is deprecated — it prints a
    /// stderr hint and then behaves exactly as `--acp`.
    #[arg(long)]
    pub acp: bool,
    /// Resume a stored session: an id, or "latest". Bare `--resume`
    /// means "latest".
    #[arg(
        long,
        default_missing_value = "latest",
        require_equals = false,
        num_args = 0..=1
    )]
    pub resume: Option<String>,
    /// Fork a stored session (copy-on-start) and resume the fork.
    /// Conflicts with `--resume` (they are two spellings of "which
    /// conversation to attach to").
    #[arg(long, conflicts_with = "resume")]
    pub fork: Option<String>,
    /// Serve ACP over HTTP/1.1 + WebSocket on this address instead
    /// of stdio (ADR 0010): `--listen 127.0.0.1:8080`. Bind is the
    /// caller's business: loopback by default, a reverse proxy owns
    /// TLS/auth beyond it. Without the flag, stdio.
    #[arg(long)]
    pub listen: Option<std::net::SocketAddr>,
    /// Marks this server as a SUBAGENT (ADR 0011): the `subagents`
    /// MCP entry is filtered from the config (depth ≤ 2 — a child
    /// cannot spawn children), and the transcript is marked
    /// `subagent_of` the parent session. Set by `buran subagents`,
    /// not by humans.
    #[arg(long)]
    pub subagent: bool,
    /// Parent session id for `subagent_of` marking (ADR 0011). Set
    /// by `buran subagents` alongside --subagent, not by humans.
    #[arg(long)]
    pub subagent_of: Option<String>,
    /// Child provider override from `[subagents].provider` (ADR 0011):
    /// base_url, model, api_key_env — set by `buran subagents`.
    #[arg(long)]
    pub subagent_provider: Option<String>,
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
    /// Conflicts with `--resume`. Under the hub (the TUI path) rides
    /// `session/load { fork: true }`; in stdio mode the fork is created
    /// pre-flight and the ACP client loads the new id via `session/load`.
    #[arg(long, conflicts_with = "resume")]
    pub fork: Option<String>,
    /// Agent command to spawn (multi mode spawns the hub with it).
    /// Since the binary consolidation (ADR 0022) the ACP serve surface
    /// is the `buran-agent` binary, and the dialect flag is
    /// required-visible: the default carries `--acp`.
    #[arg(long, default_value = "buran-agent serve --acp")]
    pub agent: String,
}

// Manual Default (not derive): `agent`'s derived None would be an empty
// string, silently diverging from the clap `default_value` above. The
// monolith's no-args TUI path builds TuiArgs programmatically and must
// match what the CLI surface actually produces.
impl Default for TuiArgs {
    fn default() -> Self {
        Self {
            hub: None,
            resume: None,
            fork: None,
            agent: "buran-agent serve --acp".to_string(),
        }
    }
}

#[derive(clap::Args, Debug, Default)]
pub struct AttachArgs {
    /// Dialect flag, mirroring `serve --acp`: bare `attach` prints the
    /// same deprecation hint and behaves as `--acp`.
    #[arg(long)]
    pub acp: bool,
    /// Hub socket path override; without it the locator resolves
    /// explicit > BURAN_HUB_SOCKET > state record > systemd > private
    /// spawn (a private hub lives for the attach session).
    #[arg(long)]
    pub socket: Option<std::path::PathBuf>,
}

/// Where the no-args default dispatch sends the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultChoice {
    /// Both stdin and stdout are TTYs: run the interactive TUI.
    Tui,
    /// At least one stream is piped: run the attach path (the stdio
    /// bridge to a hub socket).
    Attach,
}

/// Pure decision for the no-args dispatch, pinned by tests because CI
/// cannot force a real TTY: interactive only when BOTH streams are
/// terminals — a piped stdout would corrupt a TUI, and piped stdin
/// means the caller drives the process.
pub fn dispatch_default(stdin_tty: bool, stdout_tty: bool) -> DefaultChoice {
    if stdin_tty && stdout_tty {
        DefaultChoice::Tui
    } else {
        DefaultChoice::Attach
    }
}

/// Shared dispatch of the agent-side subcommands (serve/doctor/
/// subagents/mcp/sessions): both binaries run the same lib code, so the
/// thin `buran-agent` and the monolith cannot drift. Returns `Err(cmd)`
/// for anything the caller does not handle (monolith-only surfaces like
/// `tui`).
pub fn dispatch_command(cmd: Command) -> anyhow::Result<()> {
    // The deprecation hint names the spelling the user actually typed
    // (`agent` included — it is an alias, not an excuse).
    let typed_hint = match cmd {
        Command::Serve(_) => Some("serve"),
        Command::Agent(_) => Some("agent"),
        _ => None,
    };
    match cmd {
        Command::Serve(args) | Command::Agent(args) => {
            if let Some(typed) = typed_hint
                && !args.acp
            {
                eprintln!(
                    "note: bare `{typed}` is deprecated; use `{typed} --acp` (behaving as --acp)"
                );
            }
            buran::run::serve(
                args.resume,
                args.fork,
                args.listen,
                args.subagent,
                args.subagent_of,
                args.subagent_provider,
            )
        }
        Command::Doctor { add_act } => {
            if add_act {
                buran::run::doctor_add_act()?;
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(buran::run::doctor())
        }
        #[cfg(feature = "subagents")]
        Command::Subagents { serve } => {
            let project = std::env::current_dir().ok();
            let config =
                buran_core::config::Config::load(project.as_deref(), |v| std::env::var(v).ok())
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            buran::subagents::run(config, serve)
        }
        // `tool subagents` shares the bare alias's handler here so the
        // THIN agent bin (dispatch_command is its whole dispatch) can
        // serve the facade too: an agent child's .mcp.json facade must
        // run on buran-agent, which carries no monolith binary.
        #[cfg(feature = "subagents")]
        Command::Tool(buran::cli::ToolSub {
            cmd: buran::cli::ToolCommand::Subagents { serve },
        }) => {
            let project = std::env::current_dir().ok();
            let config =
                buran_core::config::Config::load(project.as_deref(), |v| std::env::var(v).ok())
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            buran::subagents::run(config, serve)
        }
        // `tool shell` must dispatch here too, for the same reason: a
        // hub-spawned agent child loads the repo's .mcp.json (which
        // registers `buran tool shell`) and serves it from the THIN
        // buran-agent process. shell-mcp is a light workspace crate —
        // it rides client-full (not the thin graph, keeping agent
        // purity), and the monolith's bin dispatch stays as the
        // idempotent second arm.
        #[cfg(feature = "client-full")]
        Command::Tool(buran::cli::ToolSub {
            cmd:
                buran::cli::ToolCommand::Shell {
                    max_timeout_ms,
                    max_output_bytes,
                    kill_grace_ms,
                },
        }) => {
            let limits = shell_mcp::limits::Limits {
                max_timeout_ms,
                max_output_bytes,
                kill_grace_ms,
            };
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(shell_mcp::serve::run(limits))
        }
        Command::Mcp { cmd } => match cmd {
            buran::cli::McpCommand::List => buran::run::mcp_list(),
        },
        Command::Sessions { cmd } => match cmd {
            buran::cli::SessionsCommand::List => buran::run::sessions_list(),
            buran::cli::SessionsCommand::Rm { id } => buran::run::sessions_rm(&id),
            buran::cli::SessionsCommand::Export { id, out } => {
                buran::run::sessions_export(&id, out.map(std::path::PathBuf::from))
            }
        },
        other => {
            anyhow::bail!("{other:?}: not an agent-side subcommand (dispatch it in the binary)")
        }
    }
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
