use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "buran-hub",
    about = "Buran session hub: registry + agent spawner on a unix socket",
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
    match cli.command.unwrap_or(Command::Serve { socket: None }) {
        Command::Serve { socket } => {
            // Never stdout under serve: it is the future ACP/stdio channel.
            tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .init();
            let socket = socket.unwrap_or_else(buran_hub::registry::default_socket_path);
            let runtime = tokio::runtime::Runtime::new()?;
            runtime.block_on(buran_hub::server::run(&socket))
        }
        Command::Attach { socket } => {
            // stdout is the client's JSON-RPC channel here too: logs go to
            // stderr only.
            tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .init();
            let runtime = tokio::runtime::Runtime::new()?;
            runtime.block_on(buran_hub::attach::run(socket))
        }
        Command::Install { print } => {
            let unit = systemd_unit();
            if print {
                println!("{unit}");
                Ok(())
            } else {
                let dir = std::env::var("HOME").unwrap_or_default() + "/.config/systemd/user";
                std::fs::create_dir_all(&dir)?;
                let path = format!("{dir}/buran-hub.service");
                std::fs::write(&path, unit)?;
                println!("installed {path}");
                Ok(())
            }
        }
    }
}

/// The systemd user unit the locator looks for
/// (`$HOME/.config/systemd/user/buran-hub.service`).
fn systemd_unit() -> String {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("buran-hub")))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "/usr/local/bin/buran-hub".to_string());
    format!(
        "[Unit]\nDescription=Buran session hub\n\n[Service]\nExecStart={exe} serve\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n"
    )
}
