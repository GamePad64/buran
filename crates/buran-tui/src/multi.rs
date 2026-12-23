//! Multi-session mode (plan Task 7, ADR 0016): the second event loop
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
use std::time::Duration;

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout};
use tokio::sync::mpsc;

use crate::hub::HubProcess;
use crate::manager::SessionManager;
use crate::overview::{
    OverviewRow, RowKind, TabBar, TabInfo, TabKind, layout_overview_with_catalog, render_overview,
    render_tab_bar,
};
use crate::ui::{self, App, Msg};
use ratcn::runtime::Ratcn;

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

/// Everything view-side the loop owns. Sessions' rich views (transcript,
/// input, question) live in the manager's slots; this is cursor + screen +
/// overlays only. One ratcn runtime is shared: only the focused slot is
/// interactive at a time, so it borrows the runtime while focused.
struct MultiApp {
    screen: Screen,
    cursor: usize,
    collapsed: HashSet<PathBuf>,
    /// `n` overlay while open.
    new_overlay: Option<NewOverlay>,
    /// A submitted (cwd, prompt) waiting for the loop to start it —
    /// key handling is sync, `start_session` is async.
    pending_start: Option<(PathBuf, Option<String>)>,
    /// Kill confirmation modal while open.
    confirm_kill: Option<ConfirmKill>,
    /// Inline rename input while open.
    rename_input: Option<RenameInput>,
    /// A confirmed kill deferred to the loop (async).
    pending_kill: Option<usize>,
    /// The hub's stored-session catalog (ADR 0020), loaded at startup.
    /// Rows of (id, cwd, title, archived); Overview appends them below
    /// the live groups; Enter on one loads it into a new slot.
    catalog: Vec<(String, String, Option<String>, bool)>,
    /// A catalog id confirmed for loading, deferred to the loop (async
    /// `load_session`).
    pending_load: Option<String>,
}

/// The `n` overlay: project path + optional initial prompt.
#[derive(Debug, Clone)]
pub struct NewOverlay {
    pub cwd: PathBuf,
    pub prompt: String,
    /// 0 = cwd, 1 = prompt.
    pub field: usize,
}

/// What one overlay key press means to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayAction {
    /// Enter: start this session (prompt None when empty).
    Submit {
        cwd: PathBuf,
        prompt: Option<String>,
    },
    /// Esc: forget it.
    Cancel,
    /// Just an edit; keep going.
    Edit,
}

impl NewOverlay {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            prompt: String::new(),
            field: 0,
        }
    }

    /// Applies one key. Enter/Ctrl-char edits are cwd-field no-ops for
    /// now (the path is prefilled; per-char path editing lands with the
    /// line-editor wiring if a workflow asks for it).
    pub fn on_key(&mut self, key: ratatui::crossterm::event::KeyEvent) -> OverlayAction {
        use ratatui::crossterm::event::KeyCode;
        match key.code {
            KeyCode::Esc => OverlayAction::Cancel,
            KeyCode::Enter => OverlayAction::Submit {
                cwd: self.cwd.clone(),
                prompt: (!self.prompt.is_empty()).then_some(self.prompt.clone()),
            },
            KeyCode::Tab => {
                self.field = (self.field + 1) % 2;
                OverlayAction::Edit
            }
            KeyCode::Char(c) => {
                if self.field == 1 {
                    self.prompt.push(c);
                }
                OverlayAction::Edit
            }
            KeyCode::Backspace => {
                if self.field == 1 {
                    self.prompt.pop();
                }
                OverlayAction::Edit
            }
            _ => OverlayAction::Edit,
        }
    }
}

pub async fn run_multi(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    options: &crate::cli::TuiOptions,
    theme: &ratcn::Theme,
) -> anyhow::Result<()> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    // Spawn vs attach (Task 4): `--hub <socket>` attaches to an external
    // hub (no ownership, nothing killed on exit); otherwise spawn the
    // TUI-owned hub as before.
    let (mut manager, base) = if let Some(socket) = &options.hub {
        let manager = SessionManager::attach_hub(socket).await?;
        (manager, None)
    } else {
        let hub = HubProcess::spawn(&options.agent, &home).await?;
        let base = hub.base_url();
        let manager = SessionManager::new(hub).await?;
        (manager, Some(base))
    };
    let mut app = MultiApp {
        screen: Screen::Overview,
        cursor: 0,
        collapsed: HashSet::new(),
        new_overlay: None,
        pending_start: None,
        confirm_kill: None,
        rename_input: None,
        pending_kill: None,
        catalog: Vec::new(),
        pending_load: None,
    };
    let mut ratcn: Ratcn<App, Msg> = Ratcn::new();
    let (key_tx, mut key_rx) = mpsc::channel::<Event>(32);
    spawn_key_reader(key_tx);
    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    // Session dialing seam: production start_session creates its own
    // transport per session against the hub base URL. Attach mode has no
    // HTTP base: startup-resume works (hub client path), but `n`-overlay
    // sessions on an attached hub dial the socket-less None base and
    // fail the transport connect honestly.
    if let Some(base) = &base {
        manager.set_hub_base(base.clone());
    }

    // Startup resume (Task 4): `--resume`/`--fork` open the stored
    // conversation as the focused tab. Resolve over a throwaway locator
    // connection (an explicit `--hub` socket, else the locator
    // precedence); the slot's own actor then does the real
    // `session/load` (fork = `{ sessionId, fork: true }` — the hub
    // spawns the child on a fresh transcript and the slot's session id
    // is the fork's own) on its per-session connection.
    if options.resume.is_some() || options.fork.is_some() {
        let target = options
            .resume
            .clone()
            .or_else(|| options.fork.clone())
            .expect("resume or fork checked above");
        let socket: Option<&std::path::Path> = options.hub.as_deref();
        let (mut conn, _provenance) = buran_hub_client::locator::locate(socket)
            .await
            .map_err(|e| anyhow::anyhow!("hub locate failed: {e}"))?;
        let id = crate::acp_client::resolve_target(&mut conn, &target).await?;
        let title = crate::acp_client::catalog_title(&mut conn, &id)
            .await
            .unwrap_or_else(|| id.clone());
        drop(conn);
        if options.fork.is_some() {
            manager.fork_session(&id, cwd.clone()).await?;
        } else {
            manager.load_session(&id, cwd.clone()).await?;
        }
        manager.set_focused(Some(0));
        manager.rename(0, title);
        // Drain the load replay BEFORE the first draw, so the history
        // reads whole rather than trickling in. Bounded: the replay is a
        // handful of notifications on the slot's stream.
        for _ in 0..50 {
            match tokio::time::timeout(Duration::from_millis(100), manager.poll_event()).await {
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
    }

    // Stored-session catalog (ADR 0020): loaded once at startup so
    // Overview can list previously stored sessions (the "closed buran,
    // reopened — no sessions" gap). Best-effort: an old hub without
    // `_buran/hubListSessions`, or a failed dial, keeps an empty
    // catalog — Overview just shows live sessions only.
    app = load_catalog(app, options).await;
    loop {
        let entries = manager.entries();
        let groups = manager.groups_by_project();
        let catalog: Vec<crate::overview::CatalogRow> = app
            .catalog
            .iter()
            .map(|(id, cwd, title, archived)| {
                (id.as_str(), cwd.as_str(), title.as_deref(), *archived)
            })
            .collect();
        let rows = layout_overview_with_catalog(&entries, &groups, &app.collapsed, &catalog);
        let tabs: Vec<TabInfo> = entries
            .iter()
            .map(|e| TabInfo {
                // Title, then the hub-minted id — never a static
                // "(starting)": a titleless session must not render a
                // label that looks permanently stuck (the exact report
                // that opened this fix).
                label: e
                    .title
                    .clone()
                    .or_else(|| e.id.clone())
                    .unwrap_or_else(|| "(starting)".into()),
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

        let mut layout = ui::DrawLayout::default();
        terminal
            .draw(|frame| {
                let [bar, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)])
                    .areas(frame.area());
                render_tab_bar(frame, bar, &tab_bar);
                match app.screen {
                    Screen::Overview => {
                        render_overview(frame, body, &rows, app.cursor, &cwd.to_string_lossy())
                    }
                    Screen::Session(i) => {
                        layout =
                            render_session_view(frame, body, &mut manager, i, &mut ratcn, theme)
                    }
                }
                if let Some(draft) = &app.new_overlay {
                    render_new_overlay(frame, frame.area(), draft);
                }
                if let Some(kill) = &app.confirm_kill {
                    render_confirm_kill(frame, frame.area(), kill);
                }
                if let Some(rename) = &app.rename_input {
                    render_rename_input(frame, frame.area(), rename);
                }
            })
            .ok();

        // A submitted overlay: start the session (async work the sync key
        // handler deferred here). Stays on Overview: the FleetView
        // pattern — launch, then move on.
        if let Some((cwd, prompt)) = app.pending_start.take() {
            manager.start_session(cwd, prompt).await?;
        }
        // Enter on a stored-session row: load it into a new slot, then
        // focus it (same flow as the startup `--resume` path minus the
        // title lookup — the row's own title is already displayed).
        if let Some(id) = app.pending_load.take() {
            // Title from the catalog row (first user message), falling
            // back to the id — same display rule as the resume path.
            let title = app
                .catalog
                .iter()
                .find(|(cid, ..)| cid == &id)
                .and_then(|(.., t, _)| t.clone());
            manager.load_session(&id, cwd.clone()).await?;
            let i = manager.entries().len().saturating_sub(1);
            if let Some(t) = title {
                manager.rename(i, t);
            }
            manager.set_focused(Some(i));
            app.screen = Screen::Session(i);
        }
        if let Some(i) = app.pending_kill.take() {
            manager.kill(i).await;
            // The killed slot's view dies with it (views live in the
            // slots); stale events for the killed index are dropped by
            // the manager's skip loop.
            // The cursor may point past the (shorter) list now.
            app.cursor = app.cursor.saturating_sub(1);
        }

        let step = tokio::select! {
            event = key_rx.recv() => match event {
                Some(Event::Key(key)) => {
                    // The overlay owns the keyboard while open.
                    if let Some(draft) = &mut app.new_overlay {
                        match draft.on_key(key) {
                            OverlayAction::Submit { cwd, prompt } => {
                                app.new_overlay = None;
                                app.pending_start = Some((cwd, prompt));
                            }
                            OverlayAction::Cancel => app.new_overlay = None,
                            OverlayAction::Edit => {}
                        }
                        MultiStep::Continue
                    } else if let Screen::Session(i) = app.screen {
                        // Esc during a live turn cancels it (the rich
                        // view's can_cancel mirrors single mode's rule:
                        // the modal Esc is consumed inside
                        // App::on_key first).
                        let live = manager
                            .slot_view(i)
                            .map(|v| v.can_cancel() || v.question.is_some())
                            .unwrap_or(false);
                        if key.code == KeyCode::Esc && live {
                            // Esc goes to the view: a live turn cancels,
                            // a pending permission question routes to the
                            // App's Esc-answers-Cancel path. Leaving to
                            // Overview must wait.
                            if manager
                                .slot_view(i)
                                .map(|v| v.can_cancel())
                                .unwrap_or(false)
                            {
                                manager.cancel(i);
                            } else if let Some(v) = manager.slot_view_mut(i) {
                                let _ = v.on_key(&mut ratcn, key);
                            }
                            MultiStep::Continue
                        } else if key.code == KeyCode::Esc || key.code == KeyCode::F(2) {
                            // Plain Esc (idle view) or F2 leaves to
                            // Overview.
                            app.screen = Screen::Overview;
                            MultiStep::Continue
                        } else {
                            // The rich view owns the keyboard: editing runs
                            // through the shared ratcn runtime; Enter
                            // submits the turn.
                            let mut step = MultiStep::Continue;
                            match manager
                                .slot_view_mut(i)
                                .map(|v| v.on_key(&mut ratcn, key))
                            {
                                Some(ui::Action::Submit(line)) => {
                                    manager.prompt(i, &line);
                                    if let Some(v) = manager.slot_view_mut(i) {
                                        v.clear_input();
                                    }
                                }
                                // Quit (Ctrl+C on an empty input) must
                                // exit cleanly through the loop's terminal
                                // restore. There is no picker: session
                                // switching lives on Overview (ADR 0016),
                                // so nothing else the view can emit needs
                                // loop-level handling.
                                Some(ui::Action::Quit) => step = MultiStep::Quit,
                                _ => {}
                            }
                            step
                        }
                    } else {
                        on_key(&mut app, &mut manager, key)
                    }
                }
                // Mouse: wheel scroll and scrollbar drag on the focused
                // session's transcript, using the rect the LAST draw
                // reported (DrawLayout is the single source of truth for
                // geometry — never re-derived by hand here).
                Some(Event::Mouse(mouse)) => {
                    if let Screen::Session(i) = app.screen {
                        let mouse = ratcn::runtime::MouseEvent::from(mouse);
                        if let Some(view) = manager.slot_view_mut(i) {
                            view.on_mouse(mouse, layout.transcript);
                        }
                    }
                    MultiStep::Continue
                }
                Some(_) => MultiStep::Continue,
                None => MultiStep::Quit,
            },
            tagged = manager.poll_event() => match tagged {
                // Client events land in their slot's view inside
                // `poll_event` itself; the loop just redraws.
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

/// Session screen: the slot's rich view (transcript, input, question
/// modal) through the same `ui::draw` the single loop uses.
fn render_session_view(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    manager: &mut SessionManager,
    index: usize,
    ratcn: &mut Ratcn<App, Msg>,
    theme: &ratcn::Theme,
) -> ui::DrawLayout {
    // Draw strictly inside the BODY area: ui::draw owning the full
    // frame overwrote the tab bar with the chat window's first row.
    if let Some(view) = manager.slot_view_mut(index) {
        ui::draw(frame, area, view, ratcn, theme)
    } else {
        ui::DrawLayout::default()
    }
}

/// Keymap: Overview navigation; Enter into a session; Esc/F2 back;
/// q/F10 quit; n/r/k manage the cursor's session.
fn on_key(app: &mut MultiApp, manager: &mut SessionManager, key: KeyEvent) -> MultiStep {
    // Kill-confirm and rename own the keyboard while open.
    if let Some(kill) = &mut app.confirm_kill {
        match kill.on_key(key) {
            ConfirmOutcome::Kill(i) => {
                app.confirm_kill = None;
                // The async kill is deferred to the loop, same as start.
                app.pending_kill = Some(i);
                return MultiStep::Continue;
            }
            ConfirmOutcome::Cancel => {
                app.confirm_kill = None;
                return MultiStep::Continue;
            }
            ConfirmOutcome::Pending => return MultiStep::Continue,
        }
    }
    if let Some(rename) = &mut app.rename_input {
        match rename.on_key(key) {
            RenameOutcome::Commit { index, title } => {
                app.rename_input = None;
                manager.rename(index, title);
                return MultiStep::Continue;
            }
            RenameOutcome::Cancel => {
                app.rename_input = None;
                return MultiStep::Continue;
            }
            RenameOutcome::Pending => return MultiStep::Continue,
        }
    }
    match app.screen {
        Screen::Overview => {
            // Ctrl+C / Ctrl+D / Esc quit from Overview too: muscle memory
            // from every other TUI expects an easy exit; `q`/F10 stay.
            let ctrl = key
                .modifiers
                .contains(ratatui::crossterm::event::KeyModifiers::CONTROL);
            if (ctrl && (key.code == KeyCode::Char('c') || key.code == KeyCode::Char('d')))
                || key.code == KeyCode::Esc
            {
                return MultiStep::Quit;
            }
            match key.code {
                KeyCode::Char('n') => {
                    app.new_overlay = Some(NewOverlay::new(
                        std::env::current_dir().unwrap_or_else(|_| ".".into()),
                    ));
                    MultiStep::Continue
                }
                KeyCode::Char('r') => {
                    if let Some(i) = cursor_session_index(app, manager) {
                        let title = manager
                            .entries()
                            .get(i)
                            .and_then(|e| e.title.clone())
                            .unwrap_or_else(String::new);
                        app.rename_input = Some(RenameInput::new(i, &title));
                    }
                    MultiStep::Continue
                }
                KeyCode::Char('d') | KeyCode::Delete => {
                    if let Some(i) = cursor_session_index(app, manager) {
                        app.confirm_kill = Some(ConfirmKill::new(i));
                    }
                    MultiStep::Continue
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    app.cursor = (app.cursor + 1).min(cursor_max(app, manager));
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
            }
        }
        // Session keys never reach here: the loop handles Screen::Session
        // inline (the rich view owns that keyboard). This arm is
        // Overview-only.
        Screen::Session(_) => MultiStep::Continue,
    }
}

/// The session index if the cursor sits on a session row.
fn cursor_session_index(app: &MultiApp, manager: &SessionManager) -> Option<usize> {
    let rows = overview_rows(app, manager);
    match rows.get(app.cursor).map(|r| &r.kind) {
        Some(RowKind::Session { index }) => Some(*index),
        _ => None,
    }
}

/// Current Overview rows: live slots plus the stored-session catalog.
fn overview_rows(app: &MultiApp, manager: &SessionManager) -> Vec<OverviewRow> {
    let entries = manager.entries();
    let groups = manager.groups_by_project();
    let catalog: Vec<crate::overview::CatalogRow> = app
        .catalog
        .iter()
        .map(|(id, cwd, title, archived)| (id.as_str(), cwd.as_str(), title.as_deref(), *archived))
        .collect();
    layout_overview_with_catalog(&entries, &groups, &app.collapsed, &catalog)
}

fn toggle_or_enter(app: &mut MultiApp, manager: &mut SessionManager) {
    let rows = overview_rows(app, manager);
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
        // Catalog rows are display-only for now: the section header
        // toggles via the shared collapse machinery (keyed on the
        // pseudo-cwd), a stored-session row carries no live entry.
        RowKind::CatalogSection { expanded } => {
            let key = PathBuf::from(crate::overview::CATALOG_SECTION_KEY);
            if *expanded {
                app.collapsed.insert(key);
            } else {
                app.collapsed.remove(&key);
            }
        }
        RowKind::Catalog { id } => {
            // Deferred: `load_session` is async, key handling is sync.
            app.pending_load = Some(id.clone());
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

/// Kill confirmation: centered one-line modal.
fn render_confirm_kill(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    _kill: &ConfirmKill,
) {
    let w = 50.min(area.width);
    let box_area = ratatui::layout::Rect {
        x: (area.width - w) / 2,
        y: area.height / 3,
        width: w,
        height: 5,
    };
    let block = ratatui::widgets::Block::default()
        .borders(ratatui::widgets::Borders::ALL)
        .title(" kill session ");
    let inner = block.inner(box_area);
    frame.render_widget(block, box_area);
    frame.render_widget(
        ratatui::widgets::Paragraph::new("Enter: kill   Esc: cancel"),
        inner,
    );
}

/// Inline rename: centered input echoing the buffer.
fn render_rename_input(
    frame: &mut ratatui::Frame,
    area: ratatui::layout::Rect,
    rename: &RenameInput,
) {
    let w = 60.min(area.width);
    let box_area = ratatui::layout::Rect {
        x: (area.width - w) / 2,
        y: area.height / 3,
        width: w,
        height: 5,
    };
    let block = ratatui::widgets::Block::default()
        .borders(ratatui::widgets::Borders::ALL)
        .title(" rename (Enter: commit, Esc: cancel) ");
    let inner = block.inner(box_area);
    frame.render_widget(block, box_area);
    frame.render_widget(
        ratatui::widgets::Paragraph::new(rename.buffer.clone()),
        inner,
    );
}

/// The New-session overlay: centered box, cwd (prefilled) + prompt
/// fields, focus mark on the active one.
fn render_new_overlay(frame: &mut ratatui::Frame, area: ratatui::layout::Rect, draft: &NewOverlay) {
    let w = 60.min(area.width);
    let h = 7.min(area.height);
    let box_area = ratatui::layout::Rect {
        x: (area.width - w) / 2,
        y: (area.height - h) / 2,
        width: w,
        height: h,
    };
    let block = ratatui::widgets::Block::default()
        .borders(ratatui::widgets::Borders::ALL)
        .title(" new session (Tab: field, Enter: start, Esc: cancel) ");
    let inner = block.inner(box_area);
    frame.render_widget(block, box_area);
    let mark = |f: usize| if draft.field == f { "▸ " } else { "  " };
    let lines = vec![
        ratatui::text::Line::from(format!("{}project: {}", mark(0), draft.cwd.display())),
        ratatui::text::Line::from(format!("{}prompt:  {}", mark(1), draft.prompt)),
    ];
    frame.render_widget(ratatui::widgets::Paragraph::new(lines), inner);
}

/// Kill confirmation: one modal, one decision.
#[derive(Debug, Clone)]
pub struct ConfirmKill {
    session_index: usize,
}

/// What a key press on the kill modal means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmOutcome {
    Kill(usize),
    Cancel,
    Pending,
}

impl ConfirmKill {
    pub fn new(session_index: usize) -> Self {
        Self { session_index }
    }

    pub fn session_index(&self) -> usize {
        self.session_index
    }

    pub fn on_key(&mut self, key: ratatui::crossterm::event::KeyEvent) -> ConfirmOutcome {
        use ratatui::crossterm::event::KeyCode;
        match key.code {
            KeyCode::Enter => ConfirmOutcome::Kill(self.session_index),
            KeyCode::Esc => ConfirmOutcome::Cancel,
            _ => ConfirmOutcome::Pending,
        }
    }
}

/// Inline rename: typed text appends to the current title; Enter
/// commits, Esc discards.
#[derive(Debug, Clone)]
pub struct RenameInput {
    session_index: usize,
    pub buffer: String,
}

/// What a key press on the rename input means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameOutcome {
    Commit { index: usize, title: String },
    Cancel,
    Pending,
}

impl RenameInput {
    pub fn new(session_index: usize, current: &str) -> Self {
        Self {
            session_index,
            buffer: current.to_string(),
        }
    }

    pub fn on_key(&mut self, key: ratatui::crossterm::event::KeyEvent) -> RenameOutcome {
        use ratatui::crossterm::event::KeyCode;
        match key.code {
            KeyCode::Enter => RenameOutcome::Commit {
                index: self.session_index,
                title: self.buffer.clone(),
            },
            KeyCode::Esc => RenameOutcome::Cancel,
            KeyCode::Backspace => {
                self.buffer.pop();
                RenameOutcome::Pending
            }
            KeyCode::Char(c) => {
                self.buffer.push(c);
                RenameOutcome::Pending
            }
            _ => RenameOutcome::Pending,
        }
    }
}

/// The highest valid cursor: the last visible row of the Overview.
fn cursor_max(app: &MultiApp, manager: &SessionManager) -> usize {
    let rows = overview_rows(app, manager);
    rows.len().saturating_sub(1)
}

/// Loads the hub's stored-session catalog into the app state (ADR 0020).
/// A missing/unreachable hub (or an old hub without the catalog method)
/// degrades to an empty catalog: the Overview just renders no
/// stored-sessions section, never an error.
async fn load_catalog(mut app: MultiApp, options: &crate::cli::TuiOptions) -> MultiApp {
    let socket: Option<&std::path::Path> = options.hub.as_deref();
    let located = buran_hub_client::locator::locate(socket).await;
    let rows = match located {
        Ok((mut conn, _)) => crate::acp_client::catalog_rows(&mut conn).await.ok(),
        Err(_) => None,
    };
    if let Some(rows) = rows {
        app.catalog = rows
            .into_iter()
            .map(|r| (r.id, r.cwd, r.title, r.archived))
            .collect();
    }
    app
}

#[cfg(test)]
mod tests {
    use crate::ui::{self, App, Msg};
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};
    use ratcn::runtime::Ratcn;

    /// Ctrl+C on a session tab must surface as `Action::Quit` from the
    /// view (the loop maps it to `MultiStep::Quit`, which runs the
    /// terminal restore).
    #[test]
    fn ctrl_c_in_session_view_yields_quit() {
        let mut app = App::default();
        let mut ratcn: Ratcn<App, Msg> = Ratcn::new();
        let area = ratatui::layout::Rect::new(0, 0, 80, 24);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        let theme = ratcn::Theme::default_dark();
        ratcn.render_into(&mut buffer, area, &app, &theme, ui::declare_input_field);
        let action = app.on_key(
            &mut ratcn,
            ratatui::crossterm::event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );
        assert!(matches!(action, ui::Action::Quit));
    }
}
