//! The `buran` monolith main (ADR 0022): one binary, every surface as a
//! subcommand. The agent-side surfaces (serve/doctor/subagents/mcp/
//! sessions) dispatch through the shared `cli::dispatch_command` — the
//! same lib code the thin `buran-agent` runs, so the two binaries cannot
//! drift. Monolith-only: `tui` and the no-args default dispatch.

#[cfg(feature = "client-full")]
use anyhow::Context;
#[cfg(feature = "client-full")]
use buran::cli::HubCommand;
use buran::cli::{Cli, Command, DefaultChoice, ToolCommand, dispatch_command, dispatch_default};
use clap::Parser;
use std::io::IsTerminal;

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        // Explicit subcommands always win over the default dispatch.
        // Agent-side surfaces share the thin agent's handler.
        Some(
            cmd @ (Command::Serve(_)
            | Command::Agent(_)
            | Command::Doctor { .. }
            | Command::Mcp { .. }
            | Command::Sessions { .. }),
        ) => dispatch_command(cmd),
        #[cfg(feature = "subagents")]
        Some(Command::Subagents { serve }) => {
            let project = std::env::current_dir().ok();
            let config =
                buran_core::config::Config::load(project.as_deref(), |v| std::env::var(v).ok())
                    .map_err(anyhow::Error::msg)?;
            buran::subagents::run(config, serve)
        }
        // `tool subagents` — the visible namespace form of the hidden
        // bare alias above: same handler, same flags.
        #[cfg(feature = "subagents")]
        Some(Command::Tool(buran::cli::ToolSub {
            cmd: buran::cli::ToolCommand::Subagents { serve },
        })) => {
            let project = std::env::current_dir().ok();
            let config =
                buran_core::config::Config::load(project.as_deref(), |v| std::env::var(v).ok())
                    .map_err(anyhow::Error::msg)?;
            buran::subagents::run(config, serve)
        }
        // The hub surface (Task 5): `buran hub` ≡ `buran-hub`. Bare
        // `buran hub` (None) defaults to Serve — the old binary did, and
        // units/scripts must survive the wrapper's retirement unchanged.
        // `hub attach` is a deprecated alias of `attach --acp` — same
        // bridge, stderr hint.
        #[cfg(feature = "client-full")]
        Some(Command::Hub(buran::cli::HubSub { cmd: None })) => {
            buran_hub::serve_cli::serve(None, false)
        }
        #[cfg(feature = "client-full")]
        Some(Command::Hub(buran::cli::HubSub {
            cmd: Some(HubCommand::Serve { socket, connectome }),
        })) => buran_hub::serve_cli::serve(socket, connectome),
        #[cfg(feature = "client-full")]
        Some(Command::Hub(buran::cli::HubSub {
            cmd: Some(HubCommand::Attach { socket }),
        })) => {
            eprintln!("note: `hub attach` is deprecated; use `attach --acp` (same bridge)");
            buran_hub::serve_cli::attach(socket)
        }
        #[cfg(feature = "client-full")]
        Some(Command::Hub(buran::cli::HubSub {
            cmd: Some(HubCommand::Install { print }),
        })) => buran_hub::install::run(print),
        // The web shell (Task 5): `buran webui` ≡ `buran-webui`, run
        // through the webui crate's lib entry.
        #[cfg(feature = "client-full")]
        Some(Command::Webui(args)) => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(buran_webui::run::run(buran_webui::run::WebuiArgs {
                hub: args.hub,
                listen: args.listen,
                web_token: args.web_token,
            }))
        }
        // `tool shell` IS the shell MCP server process (ADR 0022): the
        // handler runs shell-mcp's serve loop in-process — the MCP
        // JSON-RPC channel is this process's stdio.
        #[cfg(feature = "client-full")]
        Some(Command::Tool(buran::cli::ToolSub {
            cmd:
                ToolCommand::Shell {
                    max_timeout_ms,
                    max_output_bytes,
                    kill_grace_ms,
                },
        })) => {
            let limits = shell_mcp::limits::Limits {
                max_timeout_ms,
                max_output_bytes,
                kill_grace_ms,
            };
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(shell_mcp::serve::run(limits))
        }
        #[cfg(feature = "client-full")]
        Some(Command::Tui(args)) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(run_tui(args))
        }
        // `attach --acp` ≡ today's `buran-hub attach`; bare `attach` is
        // deprecated the same way `serve` is — a stderr hint, then the
        // same handler (the dialect is already ACP-over-stdio).
        #[cfg(feature = "client-full")]
        Some(Command::Attach(args)) => {
            // Tracing BEFORE block_on (T4 carry): the attach bridge logs
            // to stderr from async tasks — a subscriber installed inside
            // the runtime races the first frames. try_init: the TUI/serve
            // paths may have installed one already.
            let _ = tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .try_init();
            if !args.acp {
                eprintln!(
                    "note: bare `attach` is deprecated; use `attach --acp` (behaving as --acp)"
                );
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(buran_hub::attach::run(args.socket))
        }
        // Thin build (`--no-default-features`): no client surfaces are
        // compiled in — every command names the binary that handles it.
        #[cfg(not(feature = "client-full"))]
        Some(cmd @ (Command::Tui(_) | Command::Attach(_) | Command::Hub(_))) => {
            anyhow::bail!(
                "{}: this `buran` binary was built without the client-full feature",
                match cmd {
                    Command::Tui(_) => "tui",
                    Command::Hub(_) => "hub",
                    _ => "attach",
                }
            )
        }
        #[cfg(not(feature = "client-full"))]
        Some(Command::Webui(_)) => {
            anyhow::bail!("webui: this `buran` binary was built without the client-full feature")
        }
        #[cfg(not(feature = "client-full"))]
        Some(Command::Tool(buran::cli::ToolSub {
            cmd: ToolCommand::Shell { .. },
        })) => {
            anyhow::bail!(
                "tool shell: this `buran` binary was built without the client-full feature"
            )
        }
        // No args: a real terminal on both streams means a human — TUI;
        // anything piped means a caller — the attach path (Task 4).
        None => match dispatch_default(
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        ) {
            DefaultChoice::Tui => {
                #[cfg(feature = "client-full")]
                {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    rt.block_on(run_tui(buran::cli::TuiArgs::default()))
                }
                #[cfg(not(feature = "client-full"))]
                {
                    anyhow::bail!(
                        "tui: this `buran` binary was built without the client-full feature"
                    )
                }
            }
            DefaultChoice::Attach => {
                // The stdio bridge to a hub socket (ADR 0022): locator
                // defaults apply when no explicit socket was given —
                // including the private-spawn fallback (a hub appears
                // for this attach session, exactly like `buran-hub
                // attach`). The locator needs tokio.
                #[cfg(feature = "client-full")]
                {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    rt.block_on(buran_hub::attach::run(None))
                }
                #[cfg(not(feature = "client-full"))]
                {
                    anyhow::bail!(
                        "attach: this `buran` binary was built without the client-full feature"
                    )
                }
            }
        },
    }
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
    let theme = {
        let cwd = std::env::current_dir().ok();
        let config =
            buran_core::config::Config::load(cwd.as_deref(), |name| std::env::var(name).ok())
                .context("failed to load config")?;
        buran_tui::theme::resolve_theme(config.tui.theme.as_deref())
            .map_err(|e| anyhow::anyhow!("failed to resolve [tui] theme: {e}"))?
    };

    // Attach-mode caveat, surfaced BEFORE the terminal is taken (stderr
    // after setup would be hidden behind the alternate screen).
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
