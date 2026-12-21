//! The thin agent main (ADR 0022): serve/doctor/subagents/mcp/sessions
//! dispatch only. Builds with `--no-default-features` — it must not
//! pull any client-side dep (the `client-full` feature stays off). The
//! monolith `buran` binary lives in `bin/buran.rs`.

use buran::cli::{Cli, Command, McpCommand, SessionsCommand};
use clap::Parser;

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Serve {
        resume: None,
        fork: None,
        listen: None,
        subagent: false,
        subagent_of: None,
        subagent_provider: None,
    }) {
        Command::Serve {
            resume,
            fork,
            listen,
            subagent,
            subagent_of,
            subagent_provider,
        } => buran::run::serve(
            resume,
            fork,
            listen,
            subagent,
            subagent_of,
            subagent_provider,
        ),
        Command::Doctor { add_act } => {
            if add_act {
                buran::run::doctor_add_act()?;
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(buran::run::doctor())
        }
        Command::Subagents => {
            let project = std::env::current_dir().ok();
            let config =
                buran_core::config::Config::load(project.as_deref(), |v| std::env::var(v).ok())
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            buran::subagents::run(config)
        }
        Command::Mcp { cmd } => match cmd {
            McpCommand::List => buran::run::mcp_list(),
        },
        Command::Sessions { cmd } => match cmd {
            SessionsCommand::List => buran::run::sessions_list(),
            SessionsCommand::Rm { id } => buran::run::sessions_rm(&id),
            SessionsCommand::Export { id, out } => {
                buran::run::sessions_export(&id, out.map(std::path::PathBuf::from))
            }
        },
        // The monolith-only subcommands are parsed by the shared grammar
        // but dispatched over in `bin/buran.rs`; the thin agent binary
        // must reject them loudly, not silently do nothing.
        Command::Tui(_) => anyhow::bail!("tui: this binary is the thin agent; run `buran tui`"),
    }
}
