//! DEPRECATED standalone binary (ADR 0022, one-release-cycle wrapper):
//! use `buran webui` instead. Parses the same flags as before and runs
//! the same lib `run` the monolith subcommand runs.

use buran_webui::run::{WebuiArgs, run};
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "buran-webui",
    about = "Buran web UI server (deprecated: use `buran webui`)"
)]
struct Cli {
    /// Hub socket path override (default: locator precedence).
    #[arg(long)]
    hub: Option<PathBuf>,
    /// HTTP listen address.
    #[arg(long, default_value = "127.0.0.1:8090")]
    listen: std::net::SocketAddr,
    /// Shared web token; auto-generated and printed on stderr for
    /// non-loopback binds when omitted.
    #[arg(long)]
    web_token: Option<String>,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    eprintln!("deprecated: use `buran webui` instead of the `buran-webui` binary");
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(run(WebuiArgs {
        hub: cli.hub,
        listen: cli.listen,
        web_token: cli.web_token,
    }))
}
