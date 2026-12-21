//! The thin agent main (ADR 0022): serve/doctor/subagents/mcp/sessions
//! dispatch only, via the shared `cli::dispatch_command` (same lib code
//! as the monolith — one dispatch, no drift). Builds with
//! `--no-default-features` — it must not pull any client-side dep (the
//! `client-full` feature stays off). The monolith `buran` binary lives
//! in `bin/buran.rs`.

use buran::cli::{Cli, DefaultChoice, dispatch_command, dispatch_default};
use clap::Parser;
use std::io::IsTerminal;

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(cmd) => dispatch_command(cmd),
        // Default (no subcommand) mirrors the monolith: a piped caller
        // gets the attach path (Task 4); a terminal pair has no business
        // on the thin agent — the monolith owns the TUI. Attach itself
        // is a client surface (hub socket bridge), so the thin agent
        // names the binary that carries it.
        None => match dispatch_default(
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        ) {
            DefaultChoice::Attach => {
                anyhow::bail!("attach: this binary is the thin agent; run `buran attach`")
            }
            DefaultChoice::Tui => {
                anyhow::bail!("tui: this binary is the thin agent; run `buran tui`")
            }
        },
    }
}
