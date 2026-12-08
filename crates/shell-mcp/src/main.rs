//! `shell-mcp` — MCP stdio server for shell execution and process management.

mod limits;
mod proc_table;

use anyhow::Result;
use clap::{Parser, Subcommand};
use limits::Limits;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "shell-mcp",
    version,
    about = "MCP server: shell execution + process management"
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    let limits = Limits {
        max_timeout_ms: cli.max_timeout_ms,
        max_output_bytes: cli.max_output_bytes,
        kill_grace_ms: cli.kill_grace_ms,
    };
    match cli.command.unwrap_or(Commands::Serve) {
        Commands::Serve => serve(limits),
    }
}

fn serve(limits: Limits) -> Result<()> {
    // Logs go to stderr only: stdout is the MCP JSON-RPC channel.
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    tracing::debug!(
        max_timeout_ms = limits.max_timeout_ms,
        max_output_bytes = limits.max_output_bytes,
        kill_grace_ms = limits.kill_grace_ms,
        "starting shell-mcp serve"
    );
    Ok(())
}
