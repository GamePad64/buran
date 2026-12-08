//! `shell-mcp` — MCP stdio server for shell execution and process management.

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use rmcp::ServiceExt;
use shell_mcp::limits::Limits;
use shell_mcp::tools::ShellMcp;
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

#[tokio::main]
async fn serve(limits: Limits) -> Result<()> {
    // Logs go to stderr only: stdout is the MCP JSON-RPC channel. Unset
    // RUST_LOG defaults to info, not silence.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    tracing::debug!(
        max_timeout_ms = limits.max_timeout_ms,
        max_output_bytes = limits.max_output_bytes,
        kill_grace_ms = limits.kill_grace_ms,
        "starting shell-mcp serve"
    );

    // Install SIGINT/SIGTERM handlers BEFORE serve(): signals arriving
    // during startup must hit our handlers, not the process default.
    #[cfg(unix)]
    let mut term = {
        use tokio::signal::unix::{SignalKind, signal};
        signal(SignalKind::terminate()).context("failed to install SIGTERM handler")?
    };
    // On signal: sweep live children (kill is best-effort; kill_on_drop is
    // the backstop), then cancel the running service so we exit cleanly.

    let handler = ShellMcp::new(limits);
    let table = handler.table();
    let service = handler.serve(rmcp::transport::stdio()).await?;
    let signal = async {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c().await.ok();
        }
    };
    // The service join handle is shared across select arms; wrap in a
    // mutex-free await via tokio::select over a clone-free pattern: use the
    // waiting() future inside a spawned task and await its JoinHandle.
    let service_ct = service.cancellation_token();
    let mut serve_task = tokio::spawn(async move { service.waiting().await });
    let result: Result<()> = tokio::select! {
        _ = signal => {
            tracing::info!("signal received, sweeping live children");
            for pid in table.live_pids() {
                if let Err(e) = table.kill(pid).await {
                    tracing::warn!(pid, error = %e, "sweep kill failed");
                }
            }
            // Cancel after the sweep; the service exits its IO loops.
            service_ct.cancel();
            match serve_task.await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err(anyhow::Error::new(e).context("service task failed")),
                Err(e) => Err(anyhow::Error::new(e).context("service task panicked")),
            }
        }
        joined = &mut serve_task => {
            match joined {
                Ok(Ok(reason)) => tracing::info!(?reason, "service finished"),
                Ok(Err(e)) => tracing::warn!(error = %e, "service task failed"),
                Err(e) => tracing::warn!(error = %e, "service task panicked"),
            }
            Ok(())
        }
    };
    result
}
