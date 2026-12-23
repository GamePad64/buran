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
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout};
use tokio::sync::mpsc;

use crate::hub::HubProcess;
use crate::manager::SessionManager;
use crate::overview::{
    OverviewRow, RowKind, TabBar, TabInfo, TabKind, layout_overview_with_catalog,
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
    /// The Overview list's ratcn state: value-keyed cursor over rows.
    /// Collapsing a group removes rows without sliding the cursor onto a
    /// different session — the failure mode of the old positional index.
    overview: crate::overview::OverviewListState,
    collapsed: HashSet<PathBuf>,
    /// The ratcn Dialog overlay surface (new session / kill / rename):
    /// drafts live here, the engine renders and routes, the loop turns
    /// [`crate::overlay::OverlayMsg`]s into deferred async actions.
    overlay: crate::overlay::OverlayState,
    /// A submitted (cwd, prompt, fork-latest) waiting for the loop to
    /// start it — overlay handling is sync, starting is async.
    pending_start: Option<(PathBuf, Option<String>, bool)>,
    /// A confirmed kill deferred to the loop (async).
    pending_kill: Option<usize>,
    /// The hub's stored-session catalog (ADR 0020), loaded at startup.
    /// Rows of (id, cwd, title, archived); Overview appends them below
    /// the live groups; Enter on one loads it into a new slot.
    catalog: Vec<(String, String, Option<String>, bool)>,
    /// A catalog id confirmed for loading, deferred to the loop (async
    /// `load_session`).
    pending_load: Option<String>,
    /// The toast stack (ratcn): background-session deaths and hub
    /// disconnects surface here even when the user is on another tab.
    /// Display-only — painted last, no hit-testing.
    toasts: ratcn::toast::ToasterState<'static>,
    /// Per-slot statuses of the previous frame: toast emission keys off
    /// the TRANSITION into Dead/Error, not the state itself, so one
    /// dying session does not re-toast on every redraw.
    prev_statuses: Vec<crate::manager::SessionStatus>,
    /// The app's monotonic clock origin (`Instant` at loop start); push
    /// and prune stamps are `elapsed()` readings — ratcn never reads a
    /// clock itself.
    clock_origin: Instant,
    /// Whether the persistent "hub disconnected" toast is up (its id is
    /// a singleton; re-arriving on an already-dead hub must not stack).
    hub_dead_toast_up: bool,
}

/// Which session died: (slot index, whether it errored vs. died).
struct ToastEvent {
    slot: usize,
    failed: bool,
}

/// Pure transition diff: compare the previous statuses against the
/// current ones and report every slot that ENTERED Dead or Error(_)
/// this frame. Slots that were already Dead/Error stay silent — a
/// dead session's row persists on Overview and must not re-toast on
/// every redraw. Slot count mismatches (kill/load in the same frame)
/// are handled positionally up to the shorter side: a killed slot's
/// successor inherits the identity for toast purposes only, which
/// merely means a replacement session that instantly dies still toasts.
fn toast_events(
    prev: &[crate::manager::SessionStatus],
    next: &[crate::manager::SessionStatus],
) -> Vec<ToastEvent> {
    let mut events = Vec::new();
    for (i, status) in next.iter().enumerate() {
        let entered = match status {
            crate::manager::SessionStatus::Dead => {
                prev.get(i) != Some(&crate::manager::SessionStatus::Dead)
            }
            crate::manager::SessionStatus::Error(_) => {
                !matches!(prev.get(i), Some(crate::manager::SessionStatus::Error(_)))
            }
            _ => false,
        };
        if entered {
            events.push(ToastEvent {
                slot: i,
                failed: matches!(status, crate::manager::SessionStatus::Error(_)),
            });
        }
    }
    events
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
        overview: crate::overview::OverviewListState {
            items: Vec::new(),
            focused: None,
        },
        collapsed: HashSet::new(),
        overlay: crate::overlay::OverlayState::default(),
        pending_start: None,
        pending_kill: None,
        catalog: Vec::new(),
        pending_load: None,
        toasts: ratcn::toast::ToasterState::new(),
        prev_statuses: Vec::new(),
        clock_origin: Instant::now(),
        hub_dead_toast_up: false,
    };
    let mut ratcn: Ratcn<App, Msg> = Ratcn::new();
    // The tab bar is its own tiny Ratcn surface (one row, Tabs component).
    let mut bar_engine: ratcn::runtime::Ratcn<crate::overview::BarState, crate::overview::BarMsg> =
        ratcn::runtime::Ratcn::new();
    let mut overlay_engine = crate::overlay::OverlayState::engine();
    let mut list_engine: ratcn::runtime::Ratcn<
        crate::overview::OverviewListState,
        crate::overview::OverviewListMsg,
    > = ratcn::runtime::Ratcn::new();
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
        // Toast transitions: diff the current statuses against the last
        // frame's. A hub death fans out as per-slot Errors — each slot
        // gets its own transient toast, and the first such frame also
        // raises the persistent "hub disconnected" toast (dismissed by
        // replacement if the hub ever returns, which today it does not).
        let now = app.clock_origin.elapsed();
        let statuses: Vec<crate::manager::SessionStatus> =
            entries.iter().map(|e| e.status.clone()).collect();
        let any_dead = statuses.iter().any(|s| {
            matches!(
                s,
                crate::manager::SessionStatus::Error(_) | crate::manager::SessionStatus::Dead
            )
        });
        let all_gone_bad = !statuses.is_empty()
            && any_dead
            && statuses.iter().all(|s| {
                matches!(
                    s,
                    crate::manager::SessionStatus::Error(_) | crate::manager::SessionStatus::Dead
                )
            });
        for event in toast_events(&app.prev_statuses, &statuses) {
            let label = entries
                .get(event.slot)
                .and_then(|e| e.title.clone().or_else(|| e.id.clone()))
                .unwrap_or_else(|| format!("session {}", event.slot));
            let toast = if event.failed {
                ratcn::toast::Toast::error("session died")
                    .with_description(label)
                    .with_id(format!("slot-{}-failed", event.slot))
            } else {
                ratcn::toast::Toast::error("session died")
                    .with_description(label)
                    .with_id(format!("slot-{}-dead", event.slot))
            };
            app.toasts.push(toast, now);
        }
        if all_gone_bad && !app.hub_dead_toast_up {
            app.hub_dead_toast_up = true;
            app.toasts.push(
                ratcn::toast::Toast::error("hub disconnected")
                    .persistent()
                    .with_id("hub-dead"),
                now,
            );
        }
        app.prev_statuses = statuses;
        // Prune once per iteration: an expired toast vanishes from the
        // stack before the draw below renders it. The loop redraws on
        // every event anyway, so no extra wake-up is needed.
        app.toasts.prune_expired(now);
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
        let bar_state = crate::overview::BarState {
            bar: tab_bar.clone(),
            selected: active,
        };
        // Mirror the frame's rows into the ratcn list state: values are
        // stable (cwd / session index / catalog id), so the value-keyed
        // cursor survives collapsing, kills, and catalog reloads.
        app.overview.items = rows
            .iter()
            .map(|row| (row_value(&row.kind, row.label.clone()), row.label.clone()))
            .collect();

        let mut layout = ui::DrawLayout::default();
        // The Overview body rect, reported by the LAST draw — the mouse
        // handler maps screen rows through it (DrawLayout's role, for
        // the Overview screen).
        let mut overview_body = ratatui::layout::Rect::default();
        // The tab bar's own rect — the Ratcn bar surface's event seam.
        let mut tab_bar_rect = ratatui::layout::Rect::default();
        terminal
            .draw(|frame| {
                let [bar, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)])
                    .areas(frame.area());
                overview_body = body;
                tab_bar_rect = bar;
                // The ratcn bar: render_into the same buffer over the bar
                // strip; the engine's retained surface is what click events
                // route through. Project label paints around it.
                crate::overview::render_bar_into(
                    &mut bar_engine,
                    frame.buffer_mut(),
                    bar,
                    &bar_state,
                    theme,
                );
                match app.screen {
                    Screen::Overview => {
                        crate::overview::render_overview_list_into(
                            &mut list_engine,
                            frame.buffer_mut(),
                            body,
                            &app.overview,
                            theme,
                        );
                    }
                    Screen::Session(i) => {
                        layout =
                            render_session_view(frame, body, &mut manager, i, &mut ratcn, theme)
                    }
                }
                // The Dialog overlays render through their own Ratcn
                // engine into the same buffer (the dialogs dim and paint
                // above the base widgets).
                overlay_engine.render(
                    frame,
                    frame.area(),
                    &app.overlay,
                    theme,
                    crate::overlay::declare_overlay,
                );
                // Toasts paint last, display-only: they overlay the
                // buffer but never participate in hit-testing (the
                // engines' retained surfaces are untouched), and the
                // widget draws only its stack area, not the whole
                // frame's interaction.
                if !app.toasts.is_empty() {
                    ratatui::widgets::Widget::render(
                        ratcn::ToasterWidget::new(&app.toasts, app.clock_origin.elapsed())
                            .themed(theme),
                        frame.area(),
                        frame.buffer_mut(),
                    );
                }
            })
            .ok();

        // A submitted overlay: start the session (async work the sync key
        // handler deferred here). Stays on Overview: the FleetView
        // pattern — launch, then move on.
        if let Some((cwd, prompt, fork)) = app.pending_start.take() {
            if fork {
                // Fork the project's latest stored session: resolve
                // "latest" through the same locator precedence the
                // startup `--fork` path uses, then fork it. Resolution
                // failing (no stored sessions, dead hub) falls back to a
                // fresh session rather than erroring the loop.
                let resolved = async {
                    let socket: Option<&std::path::Path> = None;
                    let (mut conn, _) = buran_hub_client::locator::locate(socket).await?;
                    crate::acp_client::resolve_target(&mut conn, "latest").await
                }
                .await;
                if let Ok(id) = resolved {
                    manager.fork_session(&id, cwd.clone()).await?;
                    manager.set_focused(Some(manager.entries().len().saturating_sub(1)));
                    app.screen = Screen::Session(manager.entries().len() - 1);
                    continue;
                }
            }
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
            // the manager's skip loop. The value-keyed cursor needs no
            // shifting: a Session(i> k) value keeps naming its session.
        }

        let step = tokio::select! {
            event = key_rx.recv() => match event {
                Some(Event::Key(key)) => {
                    // A Dialog overlay owns the keyboard while open:
                    // route through the overlay engine, apply its message.
                    if overlay_open(&app.overlay) {
                        let event = ratcn::runtime::Event::try_from(Event::Key(key));
                        if let Ok(event) = event
                            && let ratcn::runtime::EventResult::Emit(msg) =
                                overlay_engine.handle_event(event, &app.overlay)
                        {
                            apply_overlay(&mut app, &mut manager, msg);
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
                        on_key(&mut app, &mut manager, &mut list_engine, key)
                    }
                }
                // Mouse: wheel scroll and scrollbar drag on the focused
                // session's transcript, using the rect the LAST draw
                // reported (DrawLayout is the single source of truth for
                // geometry — never re-derived by hand here).
                Some(Event::Mouse(mouse)) => {
                    if let Screen::Session(i) = app.screen {
                        let mouse = ratcn::runtime::MouseEvent::from(mouse);
                        // A click on the status row asks the hit-test which
                        // block it landed on: Cwd copies the full path (a
                        // toast, since a narrow bar truncates it); the rest
                        // of the row falls through to the view's scroll
                        // handling.
                        if mouse.row == layout.status.y
                            && let Some(view) = manager.slot_view(i)
                            && let Some(block) = ui::status_block_at(
                                view,
                                &view.session_info,
                                layout.status,
                                mouse.column,
                                mouse.row,
                            )
                            && matches!(block, ui::StatusBlock::Cwd)
                            && matches!(mouse.kind, ratcn::runtime::MouseKind::Down(_))
                            && let Some(info) = &view.session_info
                        {
                            use ratcn::toast::Toast;
                            let title = info.cwd.to_string_lossy().into_owned();
                            app.toasts.push(
                                Toast::info("session cwd").with_description(title).with_id(format!("cwd-{i}")),
                                app.clock_origin.elapsed(),
                            );
                        } else if let Some(view) = manager.slot_view_mut(i) {
                            view.on_mouse(mouse, layout.transcript);
                        }
                    } else if !overlay_open(&app.overlay) {
                        // Overview mouse: hover moves the cursor onto the
                        // hovered row; click activates it (same paths as
                        // the keymap's Enter). Geometry comes from the
                        // LAST draw's body rect.
                        // A click on the tab bar jumps to the tab:
                        // 0 = Overview anchor, i>0 = session i-1. Routing
                        // goes through the bar's Ratcn engine (Down + Up
                        // pair — the click commits on release); the
                        // project-label zone stays outside the engine's
                        // tabs and yields no message.
                        let hit_bar = mouse.row == tab_bar_rect.y
                            && mouse.column < tab_bar_rect.width.saturating_sub(14);
                        if hit_bar {
                            let rt_event = ratcn::runtime::Event::from(
                                ratcn::runtime::MouseEvent::from(mouse),
                            );
                            let result =
                                bar_engine.handle_event(rt_event, &bar_state);
                            if let ratcn::runtime::EventResult::Emit(
                                crate::overview::BarMsg::Selected(v),
                            ) = result
                            {
                                if v == 0 {
                                    app.screen = Screen::Overview;
                                } else {
                                    manager.set_focused(Some(v - 1));
                                    app.screen = Screen::Session(v - 1);
                                }
                            }
                        } else {
                        // Hover and clicks route through the list's Ratcn
                        // engine: the runtime hit-tests against the same
                        // tree it painted, so no hand-rolled geometry.
                        let rt_event =
                            ratcn::runtime::Event::from(ratcn::runtime::MouseEvent::from(mouse));
                        let result = list_engine.handle_event(rt_event, &app.overview);
                        match result {
                            ratcn::runtime::EventResult::Emit(
                                crate::overview::OverviewListMsg::Activated(_),
                            )
                            | ratcn::runtime::EventResult::Emit(
                                crate::overview::OverviewListMsg::Focused(Some(_)),
                            ) => {
                                if let ratcn::runtime::EventResult::Emit(
                                    crate::overview::OverviewListMsg::Activated(_),
                                ) = result
                                {
                                    toggle_or_enter(&mut app, &mut manager);
                                } else if let ratcn::runtime::EventResult::Emit(
                                    crate::overview::OverviewListMsg::Focused(v),
                                ) = result
                                {
                                    app.overview.focused = v;
                                }
                            }
                            ratcn::runtime::EventResult::Emit(
                                crate::overview::OverviewListMsg::Focused(None),
                            ) => {}
                            _ => {}
                        }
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

/// Whether a Dialog overlay is open (owns keyboard + mouse).
fn overlay_open(state: &crate::overlay::OverlayState) -> bool {
    state.new_session.is_some() || state.confirm_kill.is_some() || state.rename.is_some()
}

/// Applies one overlay message: sync state changes here, async actions
/// (start / kill) deferred to the loop.
fn apply_overlay(
    app: &mut MultiApp,
    manager: &mut SessionManager,
    msg: crate::overlay::OverlayMsg,
) {
    use crate::overlay::OverlayMsg as M;
    match msg {
        M::NewCwdChanged(state) => {
            if let Some(d) = &mut app.overlay.new_session {
                d.cwd = state;
            }
        }
        M::NewPromptChanged(state) => {
            if let Some(d) = &mut app.overlay.new_session {
                d.prompt = state;
            }
        }
        M::NewForkChanged(on) => {
            if let Some(d) = &mut app.overlay.new_session {
                d.fork_latest = on;
            }
        }
        M::NewSubmitted { cwd, prompt } => {
            let fork = app
                .overlay
                .new_session
                .as_ref()
                .map(|d| d.fork_latest)
                .unwrap_or(false);
            app.overlay.new_session = None;
            app.pending_start = Some((PathBuf::from(cwd), prompt, fork));
        }
        M::NewCancelled => app.overlay.new_session = None,
        M::KillConfirmed(i) => {
            app.overlay.confirm_kill = None;
            app.pending_kill = Some(i);
        }
        M::KillCancelled => app.overlay.confirm_kill = None,
        M::RenameChanged(state) => {
            if let Some(d) = &mut app.overlay.rename {
                d.title = state;
            }
        }
        M::RenameCommitted { index, title } => {
            app.overlay.rename = None;
            manager.rename(index, title);
        }
        M::RenameCancelled => app.overlay.rename = None,
        M::FocusMoved(f) => app.overlay.focus = f,
    }
}

/// Keymap: Overview navigation; Enter into a session; Esc/F2 back;
/// q/F10 quit; n/r/k manage the cursor's session.
#[allow(clippy::too_many_arguments)]
fn on_key(
    app: &mut MultiApp,
    manager: &mut SessionManager,
    list_engine: &mut ratcn::runtime::Ratcn<
        crate::overview::OverviewListState,
        crate::overview::OverviewListMsg,
    >,
    key: KeyEvent,
) -> MultiStep {
    // Dialog overlays never reach this arm: the loop routes their keys
    // through the overlay engine (see the key-event branch above).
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
                    // The engine's FocusState lives app-side; open parks
                    // focus and the dialog restores it on close.
                    let mut focus = std::mem::take(&mut app.overlay.focus);
                    app.overlay.open_new_session(
                        std::env::current_dir().unwrap_or_else(|_| ".".into()),
                        &mut focus,
                    );
                    app.overlay.focus = focus;
                    MultiStep::Continue
                }
                KeyCode::Char('r') => {
                    if let Some(i) = cursor_session_index(app, manager) {
                        let title = manager
                            .entries()
                            .get(i)
                            .and_then(|e| e.title.clone())
                            .unwrap_or_else(String::new);
                        let mut focus = std::mem::take(&mut app.overlay.focus);
                        app.overlay.open_rename(i, &title, &mut focus);
                        app.overlay.focus = focus;
                    }
                    MultiStep::Continue
                }
                KeyCode::Char('d') | KeyCode::Delete => {
                    if let Some(i) = cursor_session_index(app, manager) {
                        let mut focus = std::mem::take(&mut app.overlay.focus);
                        app.overlay.open_confirm_kill(i, &mut focus);
                        app.overlay.focus = focus;
                    }
                    MultiStep::Continue
                }
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') => {
                    // The ratcn list owns cursor arithmetic: route the key
                    // through its engine, apply the emitted focus move.
                    let event = ratcn::runtime::Event::try_from(Event::Key(key));
                    if let Ok(event) = event
                        && let ratcn::runtime::EventResult::Emit(msg) =
                            list_engine.handle_event(event, &app.overview)
                        && let crate::overview::OverviewListMsg::Focused(v) = msg
                    {
                        app.overview.focused = v;
                    }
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

/// The list value identifying this row, mirroring [`RowKind`]. The
/// catalog section header carries the pseudo-cwd key so collapse state
/// stays keyed the same way the old machinery did.
fn row_value(kind: &RowKind, _label: String) -> crate::overview::RowValue {
    match kind {
        RowKind::Project { cwd, .. } => crate::overview::RowValue::Project(cwd.clone()),
        RowKind::Session { index } => crate::overview::RowValue::Session(*index),
        RowKind::CatalogSection { .. } => {
            crate::overview::RowValue::Project(PathBuf::from(crate::overview::CATALOG_SECTION_KEY))
        }
        RowKind::Catalog { id } => crate::overview::RowValue::Catalog(id.clone()),
    }
}

/// The session index if the cursor sits on a session row.
fn cursor_session_index(app: &MultiApp, _manager: &SessionManager) -> Option<usize> {
    match &app.overview.focused {
        Some(crate::overview::RowValue::Session(index)) => Some(*index),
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
    // Which kind of row the focused value names: look it up in the
    // frame's rows (they carry the expanded flags the values do not).
    let Some(focused) = app.overview.focused.clone() else {
        return;
    };
    let rows = overview_rows(app, manager);
    let row = rows
        .iter()
        .find(|row| row_value(&row.kind, String::new()) == focused);
    match (focused, row.map(|r| &r.kind)) {
        (crate::overview::RowValue::Project(key), _) => {
            // A header toggles: collapsed-set membership is the toggle
            // state itself (the row's expanded flag may lag a frame).
            if app.collapsed.contains(&key) {
                app.collapsed.remove(&key);
            } else {
                app.collapsed.insert(key);
            }
        }
        (crate::overview::RowValue::Session(index), _) => {
            manager.set_focused(Some(index));
            app.screen = Screen::Session(index);
        }
        (crate::overview::RowValue::Catalog(id), _) => {
            // Deferred: `load_session` is async, key handling is sync.
            app.pending_load = Some(id);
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

    use crate::manager::SessionStatus;

    use super::toast_events;

    /// The transition diff fires only on ENTRY into Dead/Error: a
    /// session that was already dead stays silent across redraws.
    #[test]
    fn toast_events_fire_only_on_transition() {
        let prev = vec![SessionStatus::Idle, SessionStatus::Idle];
        let next = vec![SessionStatus::Error("hub gone".into()), SessionStatus::Idle];
        let events = toast_events(&prev, &next);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].slot, 0);
        assert!(events[0].failed);

        // Same state next frame: no re-toast.
        assert!(toast_events(&next, &next).is_empty());

        // Idle -> Dead is a fresh transition (different id, still fires).
        let dead = vec![SessionStatus::Error("hub gone".into()), SessionStatus::Dead];
        let events = toast_events(&next, &dead);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].slot, 1);
        assert!(!events[0].failed);
    }

    /// A pushed toast renders into the buffer and disappears once the
    /// clock advances past its TTL (ratcn's app-supplied-time rule).
    #[test]
    fn pushed_toast_renders_and_expires() {
        use std::time::Duration;

        use ratcn::toast::{Toast, ToasterState};

        let mut toasts = ToasterState::new();
        toasts.push(Toast::error("session died"), Duration::ZERO);
        let area = ratatui::layout::Rect::new(0, 0, 60, 20);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        let theme = ratcn::Theme::default_dark();
        ratatui::widgets::Widget::render(
            ratcn::ToasterWidget::new(&toasts, Duration::from_millis(100)).themed(&theme),
            area,
            &mut buffer,
        );
        let text: String = buffer
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<Vec<_>>()
            .concat();
        assert!(text.contains("session died"), "toast visible: {text:?}");

        // Past the 4-second TTL the widget paints nothing.
        let mut buffer2 = ratatui::buffer::Buffer::empty(area);
        ratatui::widgets::Widget::render(
            ratcn::ToasterWidget::new(&toasts, Duration::from_secs(10)).themed(&theme),
            area,
            &mut buffer2,
        );
        let text2: String = buffer2
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<Vec<_>>()
            .concat();
        assert!(!text2.contains("session died"), "toast expired: {text2:?}");
    }
}
