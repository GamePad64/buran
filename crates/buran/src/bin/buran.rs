//! The `buran` monolith main (ADR 0022): one binary, every surface as a
//! subcommand. Task 1 wires only `tui` (today's `buran-tui` binary);
//! every other monolith-only path is a loud "not wired yet" error so
//! nothing silently does nothing. The thin agent dispatch lives in
//! `src/main.rs` until Task 2 sorts the bin names (this bin is
//! temporarily named `buran-full` to keep the existing `buran` bin —
//! and the tests that spawn it — on the serve behavior).

mod tui {
    pub mod theme;
}

use anyhow::Context;
use buran::cli::{Cli, Command};
use buran_tui::cli::TuiOptions;
use clap::Parser;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self};
use ratatui::crossterm::{execute, terminal};

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Tui(args)) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(run_tui(args))
        }
        Some(cmd) => not_wired_yet(&cmd),
        // Default (no subcommand) is `serve` on the thin agent binary;
        // the monolith's default dispatch (TTY detection, serve/attach)
        // is Task 3 — fail loudly until it exists.
        None => anyhow::bail!("default dispatch: wired in task 3 (run a subcommand for now)"),
    }
}

/// Names the task that wires the given subcommand, so a caller of a
/// not-yet-migrated surface gets a pointer instead of silence.
fn not_wired_yet(cmd: &Command) -> anyhow::Result<()> {
    let name = match cmd {
        Command::Serve { .. } => "serve",
        Command::Doctor { .. } => "doctor",
        Command::Subagents => "subagents",
        Command::Mcp { .. } => "mcp",
        Command::Sessions { .. } => "sessions",
        Command::Tui(_) => unreachable!("tui is dispatched above"),
    };
    anyhow::bail!("{name}: wired in task 3 (the thin agent binary still handles it)")
}

async fn run_tui(args: buran::cli::TuiArgs) -> anyhow::Result<()> {
    let options = TuiOptions {
        hub: args.hub,
        resume: args.resume,
        fork: args.fork,
        agent: args.agent,
    };

    // stderr is the log sink (stdout is unused by the TUI); the TUI owns
    // the whole terminal, so logs only surface after restore.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .try_init();

    // The theme comes from the shared config ([tui] theme, global file
    // with project override). Resolved before the terminal is taken over
    // so a bad theme name fails like any other startup error, on stderr.
    let theme = {
        let cwd = std::env::current_dir().ok();
        let config =
            buran_core::config::Config::load(cwd.as_deref(), |name| std::env::var(name).ok())
                .context("failed to load config")?;
        tui::theme::resolve_theme(config.tui.theme.as_deref())
            .map_err(|e| anyhow::anyhow!("failed to resolve [tui] theme: {e}"))?
    };

    // Attach-mode caveat, surfaced BEFORE the terminal is taken (stderr
    // after setup would be hidden behind the alternate screen): with
    // `--hub`, new/resumed sessions cannot open yet — the external hub
    // speaks the socket dialect, not ACP-over-HTTP. The TUI still starts
    // (the Overview renders, the hub catalog is reachable for listing);
    // this names the loss instead of a surprise Error tab later.
    if options.hub.is_some() && (options.resume.is_some() || options.fork.is_some()) {
        eprintln!(
            "warning: --hub attach mode cannot open new or resumed sessions yet: an external \
             hub speaks the socket dialect, not ACP-over-HTTP; the session tab will show the \
             attach limitation. Run without --hub to spawn an HTTP hub."
        );
    }

    let mut terminal = setup_terminal().context("failed to enter TUI mode")?;
    let result = buran_tui::multi::run_multi(&mut terminal, &options, &theme).await;
    restore_terminal(&mut terminal)?;

    result
}

fn setup_terminal() -> anyhow::Result<Terminal<CrosstermBackend<std::io::Stdout>>> {
    terminal::enable_raw_mode().context("enable raw mode")?;
    let mut stdout = std::io::stdout();
    execute!(
        stdout,
        terminal::EnterAlternateScreen,
        event::EnableMouseCapture
    )
    .context("enter alternate screen")?;
    let backend = CrosstermBackend::new(stdout);
    Terminal::new(backend).context("create terminal")
}

fn restore_terminal(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
) -> anyhow::Result<()> {
    terminal.show_cursor().ok();
    execute!(
        terminal.backend_mut(),
        event::DisableMouseCapture,
        terminal::LeaveAlternateScreen
    )
    .ok();
    terminal::disable_raw_mode().ok();
    Ok(())
}
