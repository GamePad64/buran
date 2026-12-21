//! DEPRECATED standalone binary (ADR 0022, one-release-cycle wrapper):
//! use `buran tool shell` instead. Kept so existing `.mcp.json` entries
//! (`{"command": "shell-mcp"}`) keep working; the wrapper runs the same
//! lib serve loop the monolith subcommand runs.

use clap::{Parser, Subcommand};
use shell_mcp::limits::Limits;

#[derive(Parser)]
#[command(
    name = "shell-mcp",
    version,
    about = "MCP server: shell execution + process management (deprecated: use `buran tool shell`)"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Maximum allowed per-call timeout in milliseconds.
    #[arg(long, default_value_t = 120_000)]
    max_timeout_ms: u64,
    /// Maximum captured output per call in bytes.
    #[arg(long, default_value_t = 262_144)]
    max_output_bytes: u64,
    /// Grace period in milliseconds before SIGKILL after a termination request.
    #[arg(long, default_value_t = 3_000)]
    kill_grace_ms: u64,
}

#[derive(Subcommand)]
enum Commands {
    /// Run MCP stdio server (default)
    Serve,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    eprintln!("deprecated: use `buran tool shell` instead of the `shell-mcp` binary");
    let limits = Limits {
        max_timeout_ms: cli.max_timeout_ms,
        max_output_bytes: cli.max_output_bytes,
        kill_grace_ms: cli.kill_grace_ms,
    };
    match cli.command.unwrap_or(Commands::Serve) {
        Commands::Serve => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(shell_mcp::serve::run(limits))
        }
    }
}
