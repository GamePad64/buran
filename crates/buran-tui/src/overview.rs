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
    // Right-aligned project hint shares the header line area: rendered
    // as part of the top line when there is room, else dropped (the tab
    // bar shows the cwd too).
    let lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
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

/// Paints the bar on one row: `F2 Overview │ <tabs…>`, status badges on
/// session tabs, truncation with `…`, project right-aligned (dropped
/// when the tabs leave no room).
pub fn render_tab_bar(frame: &mut ratatui::Frame, area: Rect, bar: &TabBar) {
    let badge = |s: &SessionStatus| status_badge(s).unwrap_or(" ");
    let mut spans: Vec<ratatui::text::Span> = vec![ratatui::text::Span::from(" F2 Overview │")];
    // Keep 14 columns for the right-aligned project label.
    let avail = area.width.saturating_sub(16 + 14) as usize;
    let mut used = 0usize;
    for (i, tab) in bar.tabs.iter().enumerate() {
        let active_mark = if i == bar.active { "*" } else { " " };
        let mut chunk = format!(" {active_mark}{0} {1}", badge(&tab.status), tab.label);
        if used + chunk.chars().count() + 1 > avail {
            spans.push(ratatui::text::Span::from(" …"));
            break;
        }
        chunk.push_str(" │");
        used += chunk.chars().count();
        spans.push(ratatui::text::Span::from(chunk));
    }
    let mut line = ratatui::text::Line::from(spans);
    let taken = line.width().min(area.width as usize);
    let pad = (area.width as usize).saturating_sub(taken + bar.project.chars().count() + 1);
    line.spans.push(ratatui::text::Span::from(" ".repeat(pad)));
    line.spans
        .push(ratatui::text::Span::from(format!(" {}", bar.project)));
    frame.render_widget(Paragraph::new(line), area);
}
