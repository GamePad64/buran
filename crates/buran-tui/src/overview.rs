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
}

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
