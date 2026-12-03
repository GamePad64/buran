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
use ratatui::crossterm::event::{Event, KeyEvent, read};
use ratatui::crossterm::{execute, terminal};

// The modules live in the lib target (integration tests exercise them
// headless); the binary is a thin driver over the same code.
use buran_tui::acp_client::{AcpClient, ClientEvent, TurnHandle};
use buran_tui::{sessions, ui};

use ui::App;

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

    let mut terminal = setup_terminal().context("failed to enter TUI mode")?;
    let result = run_app(&mut terminal, cli.hub.as_deref(), cli.resume, cli.fork).await;
    restore_terminal(&mut terminal)?;

    result
}

/// The loop's outcome: what changed since the last frame.
enum Step {
    /// The user asked to exit.
    Quit,
    /// The user submitted a line; a turn starts.
    Submit(String),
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
    hub: Option<&std::path::Path>,
    resume: Option<String>,
    fork: Option<String>,
) -> anyhow::Result<()> {
    let (client, fork_note) = AcpClient::spawn(hub, resume, fork).await?;
    let mut app = App::default();
    if let Some(note) = fork_note {
        app.append_assistant(&format!("\n[fork unavailable: {note}]"));
    }
    let (key_tx, mut key_rx) = tokio::sync::mpsc::channel::<Event>(32);
    spawn_key_reader(key_tx);

    // The in-flight turn, if any.
    let mut turn: Option<TurnHandle> = None;

    loop {
        // Draw before blocking on anything: the first frame, and any
        // state change from the previous loop iteration, hit the screen
        // before the next event.
        terminal
            .draw(|frame| ui::draw(frame, &mut app))
            .context("draw failed")?;

        let step = tokio::select! {
            // Keyboard: quit, edit the input, submit a line, answer the
            // modal.
            event = key_rx.recv() => match event {
                Some(Event::Key(key)) => on_key(&mut app, key),
                // Channel closed (reader died) or non-key event: keep
                // going; non-key events just trigger the redraw above.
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
                    app.push_tool_call(&title, None);
                    Step::Continue
                }
                Some(ClientEvent::ToolCallFinished { call_id, status }) => {
                    app.push_tool_call(&call_id, Some(status));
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
                    selected: 0,
                });
            }
            Step::SwitchSession(id) => {
                switch_with_rollback(terminal, &client, &mut app, &mut turn, &id).await;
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
            app.input.clear();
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

/// Applies one key press to the app state. Submissions pass through as
/// `Step::Submit` so the loop can start the turn; everything else
/// mutates `app` in place.
fn on_key(app: &mut App, key: KeyEvent) -> Step {
    match app.on_key(key) {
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
    execute!(stdout, terminal::EnterAlternateScreen).context("enter alternate screen")?;
    let backend = CrosstermBackend::new(stdout);
    Terminal::new(backend).context("create terminal")
}

fn restore_terminal(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
) -> anyhow::Result<()> {
    terminal.show_cursor().ok();
    execute!(terminal.backend_mut(), terminal::LeaveAlternateScreen).ok();
    terminal::disable_raw_mode().ok();
    Ok(())
}
