//! Overview screen (plan Task 6): the multi-session dashboard. Two
//! responsibilities, kept apart:
//!
//! - [`layout_overview`] — pure: entries + grouping + collapsed set →
//!   flat rows (project headers interleaved with session rows). Tested
//!   directly.
//! - [`render_overview`] — paint: rows + cursor + project label. Tested
//!   through the TestBackend buffer.

use std::collections::HashSet;
use std::path::PathBuf;

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use crate::manager::{SessionEntry, SessionStatus};

/// One line of the Overview list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKind {
    /// A project header: the cwd group. `expanded` toggles on Space/Enter.
    Project { cwd: PathBuf, expanded: bool },
    /// A session row: `index` points into the manager's entries.
    Session { index: usize },
    /// The stored-sessions section header (the hub catalog, ADR 0020).
    CatalogSection { expanded: bool },
    /// A stored-session row from the catalog: the hub session id.
    Catalog { id: String },
}

/// The collapsed-set key for the catalog section. Not a real cwd: the
/// section toggle shares the `Project` collapse machinery without
/// colliding with a directory of the same name.
pub const CATALOG_SECTION_KEY: &str = "\u{0}buran-catalog-section";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewRow {
    pub kind: RowKind,
    /// Header: `name  (cwd)`. Session: the display title.
    pub label: String,
    /// Status badge glyph; None for Idle.
    pub badge: Option<&'static str>,
}

/// The status → badge map. Idle is the quiet default: a badge on every
/// idle row would drown the ones that need attention.
pub fn status_badge(status: &SessionStatus) -> Option<&'static str> {
    match status {
        SessionStatus::Streaming => Some("●"),
        SessionStatus::AwaitingPermission => Some("⏸"),
        SessionStatus::TurnDone => Some("✓"),
        SessionStatus::Error(_) | SessionStatus::Dead => Some("!"),
        SessionStatus::Starting => Some("…"),
        SessionStatus::Idle => None,
    }
}

/// Project header label: directory tail + full path in parens.
fn project_label(cwd: &std::path::Path) -> String {
    let name = cwd
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.display().to_string());
    format!("{name}  ({})", cwd.display())
}

/// Pure layout: groups → rows, collapsed groups keep their header and
/// hide their sessions.
pub fn layout_overview(
    entries: &[SessionEntry],
    groups: &[(PathBuf, Vec<usize>)],
    collapsed: &HashSet<PathBuf>,
) -> Vec<OverviewRow> {
    layout_overview_with_catalog(entries, groups, collapsed, &[])
}

/// One stored-session row of the hub catalog: (id, cwd, title, archived).
pub type CatalogRow<'a> = (&'a str, &'a str, Option<&'a str>, bool);

/// `layout_overview` plus the stored-sessions section appended below the
/// live groups. Catalog rows group by cwd like live slots (the section
/// header carries the total count; per-cwd headers are group headers).
/// The whole section collapses via the [`CATALOG_SECTION_KEY`] pseudo-cwd.
pub fn layout_overview_with_catalog(
    entries: &[SessionEntry],
    groups: &[(PathBuf, Vec<usize>)],
    collapsed: &HashSet<PathBuf>,
    catalog: &[CatalogRow<'_>],
) -> Vec<OverviewRow> {
    let mut rows = Vec::new();
    for (cwd, indexes) in groups {
        let expanded = !collapsed.contains(cwd);
        rows.push(OverviewRow {
            kind: RowKind::Project {
                cwd: cwd.clone(),
                expanded,
            },
            label: project_label(cwd),
            badge: None,
        });
        if expanded {
            for &i in indexes {
                let entry = &entries[i];
                rows.push(OverviewRow {
                    kind: RowKind::Session { index: i },
                    label: entry
                        .title
                        .clone()
                        .unwrap_or_else(|| entry.id.clone().unwrap_or_else(|| "(starting)".into())),
                    badge: status_badge(&entry.status),
                });
            }
        }
    }
    if catalog.is_empty() {
        return rows;
    }
    let section = PathBuf::from(CATALOG_SECTION_KEY);
    let expanded = !collapsed.contains(&section);
    rows.push(OverviewRow {
        kind: RowKind::CatalogSection { expanded },
        label: format!("Stored sessions ({})", catalog.len()),
        badge: None,
    });
    if expanded {
        // Catalog rows group by cwd, mirroring the live-slot grouping
        // (sorted groups, entry order within a group).
        let mut catalog_groups: Vec<(PathBuf, Vec<usize>)> = Vec::new();
        for (i, (id, cwd, _title, _archived)) in catalog.iter().enumerate() {
            let _ = id;
            match catalog_groups
                .iter_mut()
                .find(|(c, _)| c == &PathBuf::from(*cwd))
            {
                Some((_, idxs)) => idxs.push(i),
                None => catalog_groups.push((PathBuf::from(*cwd), vec![i])),
            }
        }
        catalog_groups.sort_by(|a, b| a.0.cmp(&b.0));
        for (cwd, indexes) in catalog_groups {
            rows.push(OverviewRow {
                kind: RowKind::Project {
                    cwd: cwd.clone(),
                    expanded: true,
                },
                label: project_label(&cwd),
                badge: None,
            });
            for &i in &indexes {
                let (id, _cwd, title, _archived) = catalog[i];
                rows.push(OverviewRow {
                    kind: RowKind::Catalog { id: id.to_string() },
                    // An untitled stored session falls back to its id:
                    // a label the `--resume` target accepts directly.
                    label: title.map(str::to_owned).unwrap_or_else(|| id.to_string()),
                    badge: None,
                });
            }
        }
    }
    rows
}

/// Paints the list. The cursor is an index into `rows`; the cursor row
/// carries a `▸` marker and reverse-video highlight.
pub fn render_overview(
    frame: &mut ratatui::Frame,
    area: Rect,
    rows: &[OverviewRow],
    cursor: usize,
    project_hint: &str,
) {
    if rows.is_empty() {
        let hint = Paragraph::new("no sessions — press n to start one")
            .style(Style::default().add_modifier(Modifier::DIM));
        frame.render_widget(hint, area);
        return;
    }
    // Only the visible window is painted: the catalog can hold thousands
    // of rows, and formatting all of them per frame is O(catalog) even
    // though `area.height` lines fit. The cursor scrolls the window.
    let height = usize::from(area.height).max(1);
    let start = if cursor < height {
        0
    } else {
        cursor + 1 - height
    };
    let end = (start + height).min(rows.len());
    let lines: Vec<Line> = rows[start..end]
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let i = i + start;
            let cursor_mark = if i == cursor { "▸ " } else { "  " };
            let badge = row.badge.map(|b| format!("{b} ")).unwrap_or_default();
            let (label, style) = match &row.kind {
                RowKind::Project { .. } => (
                    row.label.clone(),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                RowKind::Session { .. } => (row.label.clone(), Style::default()),
                // Catalog rows: the section header renders bold like a
                // project header, stored-session rows plain like slots.
                RowKind::CatalogSection { .. } => (
                    row.label.clone(),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                RowKind::Catalog { .. } => (row.label.clone(), Style::default()),
            };
            let mut line = Line::styled(format!("{cursor_mark}{badge}{label}"), style);
            if i == cursor {
                line.style = line.style.add_modifier(Modifier::REVERSED);
            }
            line
        })
        .collect();
    let _ = project_hint;
    frame.render_widget(Paragraph::new(lines), area);
}

/// The row index under terminal row `y` inside `area`, using the same
/// scrolling window math as [`render_overview`] (the cursor scrolls the
/// window). None when `y` is outside the painted rows — the area may
/// hold trailing blank lines.
pub fn row_index_at(area: Rect, rows: &[OverviewRow], cursor: usize, y: u16) -> Option<usize> {
    let height = usize::from(area.height).max(1);
    let start = if cursor < height {
        0
    } else {
        cursor + 1 - height
    };
    // A click above the area must not wrap to offset 0: check before
    // the saturating subtraction.
    if y < area.y {
        return None;
    }
    let offset = usize::from(y) - usize::from(area.y);
    if offset >= height {
        return None;
    }
    let index = start + offset;
    (index < rows.len()).then_some(index)
}

/// One tab in the top bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabInfo {
    pub label: String,
    pub status: SessionStatus,
    pub kind: TabKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabKind {
    Overview,
    Session,
}

/// The full top bar state: Overview anchor + one tab per session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabBar {
    pub tabs: Vec<TabInfo>,
    /// Index into `tabs` of the active one.
    pub active: usize,
    /// Right-aligned current project label.
    pub project: String,
}

// --- ratcn tab bar ----------------------------------------------------------
//
// The bar is its own tiny Ratcn surface: the runtime owns hit-testing,
// hover, and click-to-select (`TabsActivation::Automatic`), so no
// hand-written layout math has a mouse role here.

/// Which tab the bar state points at: `0` = Overview anchor, `i > 0` =
/// session `i-1`. The same value vocabulary the `Tabs` component keys on.
pub type BarValue = usize;

/// App state for the bar's Ratcn engine.
#[derive(Debug, Clone)]
pub struct BarState {
    /// The visible tabs (labels + status badges).
    pub bar: TabBar,
    /// The selected value: 0 = Overview, i>0 = session i-1.
    pub selected: BarValue,
}

/// Messages the bar's Tabs emits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BarMsg {
    /// A click (or arrow under Automatic activation) selected a tab.
    Selected(BarValue),
}

/// Declares the bar's `Tabs` into a Ratcn engine. Public for the tests.
pub fn declare_bar(ctx: &mut ratcn::runtime::DeclareCtx<'_, BarState, BarMsg>) {
    let state = ctx.state();
    let labels: Vec<ratcn::Tab<BarValue>> = state
        .bar
        .tabs
        .iter()
        .enumerate()
        .map(|(i, tab)| {
            let badge = status_badge(&tab.status).unwrap_or(" ").to_string();
            ratcn::Tab::new(i, format!("{} {}", badge, tab.label))
        })
        .collect();
    let selected = state.selected;
    ctx.component(
        ratcn::runtime::ChildId::Static("tabs"),
        ratcn::Tabs::new(labels)
            .activation(ratcn::TabsActivation::Automatic)
            .selection(move |_| Some(selected), BarMsg::Selected),
        ctx.area(),
    );
}

/// Declares and paints the bar into `buf` over `area`. The engine must
/// be the same one the events route through — render and hit-test share
/// it.
pub fn render_bar_into(
    engine: &mut ratcn::runtime::Ratcn<BarState, BarMsg>,
    buf: &mut ratatui::buffer::Buffer,
    area: Rect,
    state: &BarState,
    theme: &ratcn::Theme,
) {
    engine.render_into(buf, area, state, theme, declare_bar);
}

#[cfg(test)]
mod bar_tests {
    use super::*;
    use ratcn::runtime::EventResult;

    fn bar_state(titles: &[&str], selected: usize) -> BarState {
        let tabs = titles
            .iter()
            .map(|t| TabInfo {
                label: (*t).to_string(),
                status: SessionStatus::Idle,
                kind: TabKind::Session,
            })
            .collect();
        BarState {
            bar: TabBar {
                tabs,
                active: selected,
                project: "~/w".into(),
            },
            selected,
        }
    }

    #[test]
    fn ratcn_bar_renders_tab_labels() {
        let area = Rect::new(0, 0, 80, 1);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let mut engine = ratcn::runtime::Ratcn::new();
        render_bar_into(
            &mut engine,
            &mut buf,
            area,
            &bar_state(&["alpha", "beta"], 1),
            &ratcn::Theme::default_dark(),
        );
        let line: String = (0..80)
            .map(|x| {
                buf.cell((x, 0))
                    .map(|c| c.symbol().to_string())
                    .unwrap_or_else(|| " ".into())
            })
            .collect();
        assert!(line.contains("alpha"), "{line}");
        assert!(line.contains("beta"), "{line}");
    }

    #[test]
    fn ratcn_bar_click_selects_a_tab() {
        let area = Rect::new(0, 0, 80, 1);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let mut engine = ratcn::runtime::Ratcn::new();
        render_bar_into(
            &mut engine,
            &mut buf,
            area,
            &bar_state(&["alpha", "beta"], 0),
            &ratcn::Theme::default_dark(),
        );
        let line: String = (0..80)
            .map(|x| {
                buf.cell((x, 0))
                    .map(|c| c.symbol().to_string())
                    .unwrap_or_else(|| " ".into())
            })
            .collect();
        // Find the first column of "beta" in the rendered strip and click it.
        let beta_col = line.find("beta").expect("beta visible") as u16;
        // find() gives a byte offset; the fixture is ASCII so columns match.
        let click = |kind| {
            ratcn::runtime::Event::from(ratcn::runtime::MouseEvent::from(
                ratatui::crossterm::event::MouseEvent {
                    kind,
                    column: beta_col + 1,
                    row: 0,
                    modifiers: ratatui::crossterm::event::KeyModifiers::empty(),
                },
            ))
        };
        use ratatui::crossterm::event::MouseButton as B;
        use ratatui::crossterm::event::MouseEventKind as K;
        // A click is the press/release pair; the selection commits on release.
        let _ = engine.handle_event(click(K::Down(B::Left)), &bar_state(&["alpha", "beta"], 0));
        let msg =
            match engine.handle_event(click(K::Up(B::Left)), &bar_state(&["alpha", "beta"], 0)) {
                EventResult::Emit(msg) => msg,
                other => panic!("expected an emitted selection, got {other:?}"),
            };
        assert_eq!(msg, BarMsg::Selected(1));
    }
}

// --- ratcn overview list ----------------------------------------------------
//
// The Overview list is a ratcn `List` in its own tiny Ratcn surface: the
// runtime owns the cursor (value-keyed, so collapsing a group never
// slides the selection onto a different row), the scroll window, and the
// hover/click semantics. The hand-rolled `OverviewList` widget above and
// `row_index_at` stay only for the plain render path the tests use.

/// One row's identity in the ratcn list, mirroring [`RowKind`]. Values
/// must be unique and stable across redraws — collapsing a group removes
/// rows, and a value-keyed cursor stays on the session rather than
/// sliding onto whatever took its position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowValue {
    /// A project header (cwd group or the catalog section pseudo-cwd).
    Project(PathBuf),
    /// A live session slot: the manager's entry index.
    Session(usize),
    /// A stored-session row from the hub catalog: its session id.
    Catalog(String),
}

/// App state for the list's Ratcn engine.
#[derive(Debug, Clone)]
pub struct OverviewListState {
    /// The rows currently visible (already collapse-filtered).
    pub items: Vec<(RowValue, String)>,
    /// The cursor row.
    pub focused: Option<RowValue>,
}

/// Messages the list emits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverviewListMsg {
    /// The cursor moved (keys, wheel, runtime auto-resolution).
    Focused(Option<RowValue>),
    /// A row was committed (Enter/Space/click).
    Activated(RowValue),
}

/// Declares the list into a Ratcn engine. Public for the tests.
pub fn declare_overview_list(
    ctx: &mut ratcn::runtime::DeclareCtx<'_, OverviewListState, OverviewListMsg>,
) {
    let items: Vec<ratcn::ListItem<RowValue>> = ctx
        .state()
        .items
        .iter()
        .map(|(v, label)| ratcn::ListItem::new(v.clone(), label.clone()))
        .collect();
    let focused = ctx.state().focused.clone();
    let focused_for_selection = focused.clone();
    ctx.component(
        ratcn::runtime::ChildId::Static("sessions"),
        ratcn::List::new(items)
            .item_focus(
                move |_| focused.clone(),
                |v, _| OverviewListMsg::Focused(Some(v)),
            )
            .selection(
                move |_| focused_for_selection.clone(),
                OverviewListMsg::Activated,
            ),
        ctx.area(),
    );
}

/// Declares and paints the list into `buf` over `area`.
pub fn render_overview_list_into(
    engine: &mut ratcn::runtime::Ratcn<OverviewListState, OverviewListMsg>,
    buf: &mut ratatui::buffer::Buffer,
    area: Rect,
    state: &OverviewListState,
    theme: &ratcn::Theme,
) {
    engine.render_into(buf, area, state, theme, declare_overview_list);
}

#[cfg(test)]
mod overview_list_tests {
    use super::*;
    use ratcn::runtime::EventResult;

    fn state() -> OverviewListState {
        OverviewListState {
            items: vec![
                (RowValue::Project("/w".into()), "w  (/w)".into()),
                (RowValue::Session(0), "alpha".into()),
                (RowValue::Session(1), "beta".into()),
            ],
            focused: Some(RowValue::Session(0)),
        }
    }

    fn render(
        state: &OverviewListState,
        w: u16,
        h: u16,
    ) -> (
        ratcn::runtime::Ratcn<OverviewListState, OverviewListMsg>,
        String,
    ) {
        let area = Rect::new(0, 0, w, h);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let mut engine = ratcn::runtime::Ratcn::new();
        render_overview_list_into(
            &mut engine,
            &mut buf,
            area,
            state,
            &ratcn::Theme::default_dark(),
        );
        let text: String = (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| {
                        buf.cell((x, y))
                            .map(|c| c.symbol().to_string())
                            .unwrap_or_else(|| " ".into())
                    })
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        (engine, text)
    }

    #[test]
    fn list_renders_rows() {
        let (_, text) = render(&state(), 60, 8);
        assert!(text.contains("alpha"), "{text}");
        assert!(text.contains("beta"), "{text}");
        assert!(text.contains("w"), "{text}");
    }

    #[test]
    fn click_on_a_row_activates_it() {
        let (mut engine, text) = render(&state(), 60, 8);
        // Find the beta row (third line) and click it.
        let beta_line = text
            .lines()
            .position(|l| l.contains("beta"))
            .expect("beta row") as u16;
        let click = |kind| {
            ratcn::runtime::Event::from(ratcn::runtime::MouseEvent::from(
                ratatui::crossterm::event::MouseEvent {
                    kind,
                    column: 10,
                    row: beta_line,
                    modifiers: ratatui::crossterm::event::KeyModifiers::empty(),
                },
            ))
        };
        use ratatui::crossterm::event::MouseButton as B;
        use ratatui::crossterm::event::MouseEventKind as K;
        let st = state();
        let _ = engine.handle_event(click(K::Down(B::Left)), &st);
        let msg = match engine.handle_event(click(K::Up(B::Left)), &st) {
            EventResult::Emit(m) => m,
            other => panic!("expected activation, got {other:?}"),
        };
        assert_eq!(msg, OverviewListMsg::Activated(RowValue::Session(1)));
    }

    #[test]
    fn down_arrow_moves_the_cursor() {
        let (mut engine, _) = render(&state(), 60, 8);
        let key = |code| {
            ratcn::runtime::Event::try_from(ratatui::crossterm::event::Event::Key(
                ratatui::crossterm::event::KeyEvent::new(
                    code,
                    ratatui::crossterm::event::KeyModifiers::empty(),
                ),
            ))
            .expect("press converts")
        };
        let msg = match engine.handle_event(key(ratatui::crossterm::event::KeyCode::Down), &state())
        {
            EventResult::Emit(m) => m,
            other => panic!("expected a focus move, got {other:?}"),
        };
        assert_eq!(msg, OverviewListMsg::Focused(Some(RowValue::Session(1))));
    }
}
