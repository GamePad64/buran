//! `buran-tui`: a terminal client driving buran through the shared hub
//! (unix-socket connector, see `buran_hub_client`).
//!
//! The binary owns the terminal (raw mode + alternate screen) and runs a
//! single-threaded event loop. Keyboard events arrive over a tokio
//! channel from a dedicated reader thread (crossterm's own async stream
//! would pull in futures-util for one `.next()` call); protocol events
//! arrive through `AcpClient::next_event`; the in-flight turn is a
//! detached prompt whose stop reason the loop races too. All protocol
//! work lives in `acp_client`; all drawing in `ui`.

use anyhow::Context;
use clap::Parser;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, read};
use ratatui::crossterm::{execute, terminal};
use ratatui::layout::Rect;
use std::io::Write;

mod theme;

// The modules live in the lib target (integration tests exercise them
// headless); the binary is a thin driver over the same code.
use buran_tui::acp_client::{AcpClient, ClientEvent, TurnHandle};
use buran_tui::{sessions, ui};

use ratcn::runtime::Ratcn;
use ui::{App, Msg, progress_escape};

#[derive(Parser)]
#[command(
    name = "buran-tui",
    about = "TUI client for buran over the hub",
    version = env!("CARGO_PKG_VERSION")
)]
struct Cli {
    /// Hub socket path override; omitted resolves via the locator
    /// (BURAN_HUB_SOCKET > state record > systemd > private spawn).
    #[arg(long)]
    hub: Option<std::path::PathBuf>,
    /// Resume a stored session: an id, or "latest"; bare `--resume`
    /// means "latest". (Attach goes through the hub's session/load.)
    #[arg(
        long,
        default_missing_value = "latest",
        require_equals = false,
        num_args = 0..=1
    )]
    resume: Option<String>,
    /// Fork a stored session (copy-on-start) and resume the fork.
    /// Conflicts with `--resume`. NOT supported over the hub v1 dialect
    /// (no fork parameter on session/load): silently degrades to a
    /// resume of the named session, with a note in the transcript.
    #[arg(long, conflicts_with = "resume")]
    fork: Option<String>,
    /// Multi-session mode (ADR 0016): TUI-owned hub, parallel sessions,
    /// Overview screen.
    #[arg(long)]
    multi: bool,
    /// Agent command to spawn when no hub is found (multi mode, or the
    /// single-session fallback's private hub spawn).
    #[arg(long, default_value = "buran serve")]
    agent: String,
}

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

    let mut terminal = setup_terminal().context("failed to enter TUI mode")?;
    let result = if cli.multi {
        buran_tui::multi::run_multi(&mut terminal, &cli.agent, &theme).await
    } else {
        run_app(
            &mut terminal,
            &theme,
            cli.hub.as_deref(),
            cli.resume,
            cli.fork,
        )
        .await
    };
    restore_terminal(&mut terminal)?;

    result
}

/// The loop's outcome: what changed since the last frame.
enum Step {
    /// The user asked to exit.
    Quit,
    /// The user submitted a line; a turn starts.
    Submit(String),
    /// The user asked to cancel the in-flight turn.
    Cancel,
    /// The user asked for the session picker.
    OpenPicker,
    /// The user picked a session; switch with rollback.
    SwitchSession(String),
    /// The user asked for the hub-link QR overlay.
    ShowQr,
    /// Only view state changed; redraw and loop.
    Continue,
}

async fn run_app(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    theme: &ratcn::Theme,
    hub: Option<&std::path::Path>,
    resume: Option<String>,
    fork: Option<String>,
) -> anyhow::Result<()> {
    let (client, fork_note) = AcpClient::spawn(hub, resume, fork).await?;
    let mut app = App::default();
    if let Some(note) = fork_note {
        app.append_assistant(&format!("\n[fork unavailable: {note}]"));
    }
    // Status bar's right blocks: cwd is known locally; the provider/model
    // label comes from the same config the spawned agent loaded (the
    // context-usage block fills from the agent's UsageUpdates, not here).
    {
        let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
        let model =
            buran_core::config::Config::load(Some(cwd.as_path()), |name| std::env::var(name).ok())
                .ok()
                .and_then(|config| config.provider)
                .map(|provider| format!("{}/{}", provider.name, provider.model));
        app.session_info = Some(ui::SessionInfo {
            cwd,
            model,
            ..Default::default()
        });
    }
    // The ratcn component runtime and its theme live beside the app state;
    // the input line is a ratcn TextArea whose edits arrive as messages.
    let mut ratcn: Ratcn<App, Msg> = Ratcn::new();
    let (key_tx, mut key_rx) = tokio::sync::mpsc::channel::<Event>(32);
    spawn_key_reader(key_tx);

    // The in-flight turn, if any.
    let mut turn: Option<TurnHandle> = None;
    // Last frame's streaming state, for OSC 9;4 edge emission (the escape
    // goes out only on a transition, not every redraw).
    let mut last_streaming = app.streaming;

    loop {
        // Draw before blocking on anything: the first frame, and any
        // state change from the previous loop iteration, hit the screen
        // before the next event.
        // Animate the spinner before drawing: while streaming, every loop
        // iteration (any event or turn completion) yields the next glyph.
        if app.streaming {
            app.spin_frame = app.spin_frame.wrapping_add(1);
        }
        terminal
            .draw(|frame| ui::draw(frame, &mut app, &mut ratcn, theme))
            .context("draw failed")?;

        // OSC 9;4 edge emission, after the frame so the escape never
        // interleaves with a partial ratatui diff. crossterm's execute!
        // writes straight to stdout — safe here: the TUI owns the terminal,
        // and the write lands between complete frames.
        if app.streaming != last_streaming {
            let session = client.current_session_id().map(|s| s.to_string());
            let escape = progress_escape(app.streaming, session.as_deref());
            let _ = std::io::stdout().write_all(escape.as_bytes());
            let _ = std::io::stdout().flush();
            last_streaming = app.streaming;
        }

        let step = tokio::select! {
            // Keyboard: quit, edit the input, submit a line, answer the
            // modal, cancel the turn.
            event = key_rx.recv() => match event {
                Some(Event::Key(key)) => on_key(&mut app, &mut ratcn, &client, key),
                // Mouse: wheel scroll and scrollbar drag on the transcript.
                // The transcript band is recomputed here the same way `draw`
                // lays it out; a one-row drift between the two is harmless
                // for wheel/drag hit-testing.
                Some(Event::Mouse(mouse)) => {
                    // Convert to the runtime vocabulary (crossterm mouse
                    // events are all representable, hence the infallible
                    // `From`).
                    let mouse = ratcn::runtime::MouseEvent::from(mouse);
                    let area = Rect::from(terminal.size().unwrap_or_default());
                    let transcript = Rect {
                        height: area.height.saturating_sub(2),
                        ..area
                    };
                    app.on_mouse(mouse, transcript);
                    Step::Continue
                }
                // Channel closed (reader died) or other events: keep
                // going; they just trigger the redraw above.
                Some(_) => Step::Continue,
                None => Step::Quit,
            },
            // Protocol traffic: chunks append to the transcript; a
            // question parks in the app until answered through `ui`.
            event = client.next_event() => match event {
                Some(ClientEvent::Text(chunk)) => {
                    app.append_assistant(&chunk);
                    Step::Continue
                }
                // Replayed prior user turn (session/load): rendered as a
                // user line, never merged into assistant text.
                Some(ClientEvent::UserText(chunk)) => {
                    app.push_user(&chunk);
                    Step::Continue
                }
                Some(ClientEvent::Question(question)) => {
                    app.question = Some(question);
                    Step::Continue
                }
                // Command registry: the hub dialect does not forward the
                // agent's available_commands_update as a typed event; the
                // slash menu stays empty until a hub extension carries it.
                Some(ClientEvent::PermissionResolved { request_id }) => {
                    // The question settled hub-wide (another subscriber
                    // answered, or the forward failed): close the modal.
                    if let Some(q) = app.question.take()
                        && q.request_id() == request_id
                    {
                        app.push_permission(&q, "resolved elsewhere");
                    }
                    Step::Continue
                }
                // Tool-call transparency (ADR 0012 sibling): under
                // allow_all no modal asks — the transcript shows calls.
                Some(ClientEvent::ToolCallStarted { title }) => {
                    app.push_tool_call(&title, None, None);
                    Step::Continue
                }
                Some(ClientEvent::ToolCallOutput { text }) => {
                    app.append_tool_output(&text);
                    Step::Continue
                }
                // End-of-turn context usage: updates the status bar's
                // rightmost block.
                Some(ClientEvent::Usage { used, size }) => {
                    let info = app.session_info.get_or_insert_with(Default::default);
                    info.context_used = Some(used);
                    info.context_size = size;
                    Step::Continue
                }
                Some(ClientEvent::ToolCallFinished {
                    call_id,
                    status,
                    diff,
                }) => {
                    app.push_tool_call(&call_id, Some(status), diff);
                    Step::Continue
                }
                // Agent connection closed: exit cleanly.
                None => Step::Quit,
            },
            // Turn completion, only while a turn is in flight.
            result = async {
                match turn.as_mut() {
                    Some(turn) => turn.stop_reason().await,
                    None => std::future::pending().await,
                }
            } => {
                app.streaming = false;
                match result {
                    Ok(reason) => app.append_assistant(&format!("\n[{reason:?}]")),
                    Err(error) => app.append_assistant(&format!("\n[error: {error}]")),
                }
                turn = None;
                Step::Continue
            }
        };

        match step {
            Step::Quit => break,
            Step::Continue => {}
            Step::Submit(line) => {
                app.streaming = true;
                turn = Some(client.prompt_detached(line));
            }
            Step::Cancel => {
                client.cancel();
                // The actual stop arrives as the prompt's Cancelled reason
                // on the turn arm; the note only tells the user the
                // request went out.
                app.append_assistant("\n[cancel requested]");
            }
            Step::OpenPicker => {
                let catalog = client.list_sessions().await.unwrap_or_default();
                let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
                // Same picker UI, hub catalog: loadable rows are this
                // directory's sessions (loadSession is cwd-pinned
                // agent-side), other-directory sessions are a count.
                let (rows, hidden) = sessions::hub_catalog(&catalog, &cwd);
                app.picker = Some(ui::Picker {
                    rows,
                    hidden,
                    ..ui::Picker::default()
                });
            }
            Step::SwitchSession(id) => {
                switch_with_rollback(terminal, &client, &mut app, &mut turn, &id).await;
                // The terminal tab now names the session that just became
                // active (OSC 0; a failed switch rolled back, so name what
                // the client actually points at).
                let session = client.current_session_id().map(|s| s.to_string());
                let escape = progress_escape(app.streaming, session.as_deref());
                let _ = std::io::stdout().write_all(escape.as_bytes());
                let _ = std::io::stdout().flush();
            }
            Step::ShowQr => {
                // Fetched over the live connection (never rebuilt
                // locally); a connectome-off hub answers with an error,
                // surfaced as a transcript note instead of an overlay.
                match client.fetch_hub_qr().await {
                    Ok(art) => {
                        let lines: Vec<ratatui::text::Line<'static>> = art
                            .lines()
                            .map(|l| ratatui::text::Line::raw(l.to_string()))
                            .collect();
                        app.qr = Some(lines);
                    }
                    Err(error) => {
                        app.append_assistant(&format!("\n[hub link unavailable: {error}]"));
                    }
                }
            }
        }
    }

    client.shutdown();
    Ok(())
}

/// Switches the view and client to `id`; on failure re-loads the previous
/// session so the screen never sits empty, and surfaces the error in the
/// transcript. The previous session id must be known before clearing.
async fn switch_with_rollback(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    client: &AcpClient,
    app: &mut ui::App,
    turn: &mut Option<TurnHandle>,
    id: &str,
) {
    // Blocked earlier (picker opens only when idle), but the guard stays:
    // switch_with_rollback is the only place allowed to touch sessions,
    // so its own invariant lives here, not in the key handler.
    if turn.is_some() {
        app.append_assistant("\n[session switch blocked: a turn is in flight]");
        return;
    }
    let previous = client.current_session_id();
    // Clear the view BEFORE the load: replay must rebuild from empty, not
    // append onto the old conversation.
    app.entries.clear();
    app.scroll = None;
    terminal.clear().ok();
    match client.switch_session(id.to_string()).await {
        Ok(_) => {
            // Replay arrives through next_event in the main loop; nothing
            // else to do here. The draft input is gone by design.
            app.clear_input();
        }
        Err(error) => {
            // Roll the view and the client back to the session that works.
            if let Some(prev) = &previous {
                let _ = client.switch_session(prev.clone()).await;
            }
            app.entries.clear();
            app.scroll = None;
            app.append_assistant(&format!("\n[session switch failed: {error}]"));
        }
    }
}

/// Applies one key press. Esc during a live turn cancels it (the
/// permission modal and the picker keep their own Esc semantics — they
/// are consumed inside `App::on_key` / checked before this arm via
/// `can_cancel`). Submissions pass through as `Step::Submit` so the loop
/// can start the turn; everything else mutates `app` in place.
fn on_key(app: &mut App, ratcn: &mut Ratcn<App, Msg>, _client: &AcpClient, key: KeyEvent) -> Step {
    if key.code == KeyCode::Esc && app.can_cancel() {
        return Step::Cancel;
    }
    match app.on_key(ratcn, key) {
        ui::Action::Submit(line) => Step::Submit(line),
        ui::Action::Quit => Step::Quit,
        ui::Action::OpenPicker => Step::OpenPicker,
        ui::Action::SwitchSession(id) => Step::SwitchSession(id),
        ui::Action::ShowQr => Step::ShowQr,
        ui::Action::None => Step::Continue,
    }
}

/// Reads crossterm events on a dedicated blocking thread and forwards
/// them to the loop. The thread parks in `read()` — cheap for a TUI,
/// and it sidesteps crossterm's async stream (a futures-util pull-in
/// for one method).
fn spawn_key_reader(tx: tokio::sync::mpsc::Sender<Event>) {
    std::thread::spawn(move || {
        while let Ok(event) = read() {
            if tx.blocking_send(event).is_err() {
                break; // loop dropped the receiver: shut down
            }
        }
    });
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
