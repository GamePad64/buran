//! `buran-tui` binary: a thin driver. It parses the CLI, resolves the
//! theme, owns the terminal (raw mode + alternate screen), and hands
//! everything to one loop: `multi::run_multi` (ADR 0016) is the only
//! mode — the old single-session loop is gone. The loop runs the
//! Overview (sessions grouped by project, `n`/`r`/`d` management) and
//! one rich Session view per tab (transcript, input, permission
//! question via `ui::draw`), each backed by a manager slot over its
//! own ACP-over-HTTP connection to the TUI-owned hub child. `--hub`
//! attaches to an external hub's catalog (socket dialect — see the
//! attach limitation in ADR 0016); `--resume`/`--fork` open startup
//! tabs through the session catalog. All protocol work lives in the
//! lib (`manager`, `acp_client`, `multi`); all drawing in `ui`.

use anyhow::Context;
use buran_tui::cli::Cli;
use clap::Parser;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self};
use ratatui::crossterm::{execute, terminal};

mod theme;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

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
        theme::resolve_theme(config.tui.theme.as_deref())
            .map_err(|e| anyhow::anyhow!("failed to resolve [tui] theme: {e}"))?
    };

    // Attach-mode caveat, surfaced BEFORE the terminal is taken (stderr
    // after setup would be hidden behind the alternate screen): with
    // `--hub`, new/resumed sessions cannot open yet — the external hub
    // speaks the socket dialect, not ACP-over-HTTP. The TUI still starts
    // (the Overview renders, the hub catalog is reachable for listing);
    // this names the loss instead of a surprise Error tab later.
    if cli.hub.is_some() && (cli.resume.is_some() || cli.fork.is_some()) {
        eprintln!(
            "warning: --hub attach mode cannot open new or resumed sessions yet: an external \
             hub speaks the socket dialect, not ACP-over-HTTP; the session tab will show the \
             attach limitation. Run without --hub to spawn an HTTP hub."
        );
    }

    let mut terminal = setup_terminal().context("failed to enter TUI mode")?;
    let result = buran_tui::multi::run_multi(&mut terminal, &cli, &theme).await;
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
