//! Multi-session mode (plan Task 7, ADR 0015): the second event loop
//! behind `--multi`. Spawns the TUI-owned hub, runs N session actors
//! over it, renders the two screens (Overview / Session) with the tab
//! bar, and enforces the single-modal permission policy (Review Focus
//! #2): a background session's question never opens a modal — it
//! badges; the modal opens when the user focuses that session.
//!
//! Scope note: `n` (new session), `r` (rename) and kill-confirm land
//! in Tasks 8–9 — this loop is the navigation/status/permission
//! skeleton they plug into.

use std::collections::HashSet;
use std::path::PathBuf;

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout};
use tokio::sync::mpsc;

use crate::hub::HubProcess;
use crate::manager::{SessionManager, SessionStatus};
use crate::overview::{
    RowKind, TabBar, TabInfo, TabKind, layout_overview, render_overview, render_tab_bar,
};
use crate::session_actor::ActorEvent;

/// Which screen the user is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Overview,
    Session(usize),
}

enum MultiStep {
    Quit,
    Continue,
}

/// Everything view-side the loop owns. Sessions' data lives in the
/// manager; this is cursor + screen + view buffers only.
struct MultiApp {
    screen: Screen,
    cursor: usize,
    collapsed: HashSet<PathBuf>,
    /// Background transcripts: text buffered while the user is on
    /// another screen. `Screen::Session(i)` renders from here.
    transcripts: std::collections::HashMap<usize, Vec<String>>,
}

pub async fn run_multi(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    agent_command: &str,
) -> anyhow::Result<()> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let hub = HubProcess::spawn(agent_command, &home).await?;
    let base = hub.base_url();
    let mut manager = SessionManager::new(hub).await?;
    let mut app = MultiApp {
        screen: Screen::Overview,
        cursor: 0,
        collapsed: HashSet::new(),
        transcripts: Default::default(),
    };
    let (key_tx, mut key_rx) = mpsc::channel::<Event>(32);
    spawn_key_reader(key_tx);
    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    // Session dialing seam: production start_session creates its own
    // transport per session against the hub base URL.
    manager.set_hub_base(base);

    loop {
        let entries = manager.entries();
        let groups = manager.groups_by_project();
        let rows = layout_overview(&entries, &groups, &app.collapsed);
        let tabs: Vec<TabInfo> = entries
            .iter()
            .map(|e| TabInfo {
                label: e.title.clone().unwrap_or_else(|| "(starting)".into()),
                status: e.status.clone(),
                kind: TabKind::Session,
            })
            .collect();
        let active = match app.screen {
            Screen::Overview => 0,
            Screen::Session(i) => i + 1,
        };
        let tab_bar = TabBar {
            tabs,
            active,
            project: cwd.to_string_lossy().into_owned(),
        };

        terminal
            .draw(|frame| {
                let [bar, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)])
                    .areas(frame.area());
                render_tab_bar(frame, bar, &tab_bar);
                match app.screen {
                    Screen::Overview => {
                        render_overview(frame, body, &rows, app.cursor, &cwd.to_string_lossy())
                    }
                    Screen::Session(i) => render_session_view(frame, body, &manager, i, &app),
                }
            })
            .ok();

        let step = tokio::select! {
            event = key_rx.recv() => match event {
                Some(Event::Key(key)) => on_key(&mut app, &mut manager, key),
                Some(_) => MultiStep::Continue,
                None => MultiStep::Quit,
            },
            tagged = manager.poll_event() => match tagged {
                Some((index, ActorEvent::Client(evt))) => {
                    ingest_client_event(&mut app, index, evt);
                    MultiStep::Continue
                }
                Some(_) => MultiStep::Continue,
                None => MultiStep::Quit,
            },
        };

        match step {
            MultiStep::Quit => break,
            MultiStep::Continue => {}
        }
    }
    manager.shutdown().await;
    Ok(())
}

/// Session screen: buffered transcript (background text included) plus
/// a status line. Input wiring lands in Task 8.
fn render_session_view(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    manager: &SessionManager,
    index: usize,
    app: &MultiApp,
) {
    let entries = manager.entries();
    let Some(entry) = entries.get(index) else {
        return;
    };
    let title = entry.title.clone().unwrap_or_else(|| "(starting)".into());
    let mut lines = vec![ratatui::text::Line::from(format!("── {title} ──"))];
    if let Some(buf) = app.transcripts.get(&index) {
        for chunk in buf {
            for l in chunk.lines() {
                lines.push(ratatui::text::Line::from(l.to_string()));
            }
        }
    }
    lines.push(ratatui::text::Line::from(""));
    let status_line = match &entry.status {
        SessionStatus::AwaitingPermission => "⏸ permission pending — Enter reviews it",
        SessionStatus::TurnDone => "✓ turn done",
        _ => "",
    };
    if !status_line.is_empty() {
        lines.push(ratatui::text::Line::from(status_line));
    }
    frame.render_widget(ratatui::widgets::Paragraph::new(lines), area);
}

/// Ingests one client event: text buffers to the per-session transcript.
/// A Question never opens a modal here — the manager's AwaitingPermission
/// badge + the Enter-to-review path carry it (Review Focus #2).
fn ingest_client_event(app: &mut MultiApp, index: usize, evt: crate::acp_client::ClientEvent) {
    use crate::acp_client::ClientEvent;
    if let ClientEvent::Text(t) = evt {
        app.transcripts.entry(index).or_default().push(t);
    }
}

/// Keymap: Overview navigation; Enter into a session; Esc/F2 back;
/// q/F10 quit. (n/r/k land in Tasks 8–9.)
fn on_key(app: &mut MultiApp, manager: &mut SessionManager, key: KeyEvent) -> MultiStep {
    match app.screen {
        Screen::Overview => match key.code {
            KeyCode::Char('q') | KeyCode::F(10) => MultiStep::Quit,
            KeyCode::Down | KeyCode::Char('j') => {
                app.cursor += 1;
                MultiStep::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.cursor = app.cursor.saturating_sub(1);
                MultiStep::Continue
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                toggle_or_enter(app, manager);
                MultiStep::Continue
            }
            _ => MultiStep::Continue,
        },
        Screen::Session(i) => match key.code {
            KeyCode::F(2) | KeyCode::Esc => {
                app.screen = Screen::Overview;
                MultiStep::Continue
            }
            KeyCode::Enter
                if manager
                    .entries()
                    .get(i)
                    .map(|e| e.status == SessionStatus::AwaitingPermission)
                    == Some(true) =>
            {
                // Review path: focusing clears the badge; the actor's
                // question surfaces through the UI in Task 8's modal.
                manager.set_focused(Some(i));
                MultiStep::Continue
            }
            _ => MultiStep::Continue,
        },
    }
}

fn toggle_or_enter(app: &mut MultiApp, manager: &mut SessionManager) {
    let entries = manager.entries();
    let groups = manager.groups_by_project();
    let rows = layout_overview(&entries, &groups, &app.collapsed);
    let Some(row) = rows.get(app.cursor) else {
        return;
    };
    match &row.kind {
        RowKind::Project { cwd, expanded } => {
            let cwd: PathBuf = cwd.clone();
            if *expanded {
                app.collapsed.insert(cwd);
            } else {
                app.collapsed.remove(&cwd);
            }
        }
        RowKind::Session { index } => {
            manager.set_focused(Some(*index));
            app.screen = Screen::Session(*index);
        }
    }
}

/// Reads crossterm events on a dedicated blocking thread (same ruling
/// as the single-session loop: a thread parks in `read()`).
fn spawn_key_reader(tx: tokio::sync::mpsc::Sender<Event>) {
    std::thread::spawn(move || {
        use ratatui::crossterm::event::read;
        while let Ok(event) = read() {
            if tx.blocking_send(event).is_err() {
                break;
            }
        }
    });
}
