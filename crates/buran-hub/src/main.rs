//! DEPRECATED standalone binary (ADR 0022, one-release-cycle wrapper):
//! use `buran hub` / `buran hub attach` instead. Kept so systemd units,
//! scripts, and the locator's legacy fallback keep working; the wrapper
//! runs the same lib handlers the monolith subcommand runs.

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "buran-hub",
    about = "Buran session hub: registry + agent spawner on a unix socket (deprecated: use `buran hub`)",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the hub on a unix socket (default). The locator (Task 3)
    /// spawns exactly `buran-hub serve --socket <path>` for private hubs.
    Serve {
        /// Socket path (default: $XDG_RUNTIME_DIR/buran/hub.sock).
        #[arg(long)]
        socket: Option<std::path::PathBuf>,
        /// Announce this hub on connectome and accept remote sessions.
        /// Prints a QR of the hub link to stderr. The unix socket is unchanged.
        #[arg(long)]
        connectome: bool,
    },
    /// Attach to a running hub (locate or spawn a private one) and proxy
    /// stdio JSON-RPC both ways: a stdio ACP client (Zed) drives the hub
    /// through this bridge. Never writes logs to stdout.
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

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    eprintln!("deprecated: use `buran hub` instead of the `buran-hub` binary");
    match cli.command.unwrap_or(Command::Serve {
        socket: None,
        connectome: false,
    }) {
        Command::Serve { socket, connectome } => buran_hub::serve_cli::serve(socket, connectome),
        Command::Attach { socket } => buran_hub::serve_cli::attach(socket),
        Command::Install { print } => buran_hub::install::run(print),
    }
}
