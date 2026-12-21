//! The `buran` monolith main (ADR 0022): one binary, every surface as a
//! subcommand. Task 2 sorts the bin names: this is now `buran`, the
//! thin agent is `buran-agent`. Wired so far: `tui` (today's
//! `buran-tui` binary, `client-full`-gated); every other monolith-only
//! path is a loud "not wired yet" error so nothing silently does
//! nothing. Default dispatch (TTY detection, serve/attach) is Task 3.

#[cfg(feature = "client-full")]
use anyhow::Context;
use buran::cli::{Cli, Command};
use clap::Parser;

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        #[cfg(feature = "client-full")]
        Some(Command::Tui(args)) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(run_tui(args))
        }
        #[cfg(feature = "client-full")]
        Some(cmd) => not_wired_yet(&cmd),
        // Thin build (`--no-default-features`): no client surfaces are
        // compiled in — every command names the binary that handles it.
        #[cfg(not(feature = "client-full"))]
        Some(cmd) => thin_reject(&cmd),
        // Default (no subcommand) is `serve` on the thin agent binary;
        // the monolith's default dispatch (TTY detection, serve/attach)
        // is Task 3 — fail loudly until it exists.
        None => anyhow::bail!("default dispatch: wired in task 3 (run a subcommand for now)"),
    }
}

/// Names the task that wires the given subcommand, so a caller of a
/// not-yet-migrated surface gets a pointer instead of silence.
#[cfg(feature = "client-full")]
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

/// The monolith built without `client-full` has no surfaces compiled
/// in; every command names the binary that actually handles it.
#[cfg(not(feature = "client-full"))]
fn thin_reject(cmd: &Command) -> anyhow::Result<()> {
    let name = match cmd {
        Command::Serve { .. } => "serve",
        Command::Doctor { .. } => "doctor",
        Command::Subagents => "subagents",
        Command::Mcp { .. } => "mcp",
        Command::Sessions { .. } => "sessions",
        Command::Tui(_) => "tui",
    };
    anyhow::bail!(
        "{name}: this `buran` binary was built without the client-full feature; \
         run `buran-agent` for {name}"
    )
}

#[cfg(feature = "client-full")]
async fn run_tui(args: buran::cli::TuiArgs) -> anyhow::Result<()> {
    let options = buran_tui::cli::TuiOptions {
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
    // Theme resolution lives in the buran-tui lib (Task 2 carry-over):
    // it was previously duplicated as an orphaned copy in this crate.
    let theme = {
        let cwd = std::env::current_dir().ok();
        let config =
            buran_core::config::Config::load(cwd.as_deref(), |name| std::env::var(name).ok())
                .context("failed to load config")?;
        buran_tui::theme::resolve_theme(config.tui.theme.as_deref())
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

#[cfg(feature = "client-full")]
fn setup_terminal()
-> anyhow::Result<ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>> {
    use ratatui::crossterm::{event, execute, terminal};

    terminal::enable_raw_mode().context("enable raw mode")?;
    let mut stdout = std::io::stdout();
    execute!(
        stdout,
        terminal::EnterAlternateScreen,
        event::EnableMouseCapture
    )
    .context("enter alternate screen")?;
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    ratatui::Terminal::new(backend).context("create terminal")
}

#[cfg(feature = "client-full")]
fn restore_terminal(
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
) -> anyhow::Result<()> {
    use ratatui::crossterm::{event, execute, terminal};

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
