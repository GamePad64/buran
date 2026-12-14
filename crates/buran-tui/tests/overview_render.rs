//! Overview screen render tests (plan Task 6) on TestBackend — same
//! offscreen pattern as `picker_render.rs`. `layout_overview` is pure
//! and asserted directly; `render_overview` is asserted through the
//! backend buffer text.

use std::collections::HashSet;
use std::path::PathBuf;

use buran_tui::manager::{SessionEntry, SessionStatus};
use buran_tui::overview::{OverviewRow, RowKind, layout_overview, render_overview};

fn entry(id: &str, title: Option<&str>, cwd: &str, status: SessionStatus) -> SessionEntry {
    SessionEntry {
        id: Some(id.into()),
        title: title.map(str::to_owned),
        cwd: PathBuf::from(cwd),
        status,
    }
}

fn entries() -> Vec<SessionEntry> {
    vec![
        entry(
            "a1",
            Some("refactor-auth"),
            "/work/buran",
            SessionStatus::Streaming,
        ),
        entry(
            "a2",
            Some("fix-tests"),
            "/work/buran",
            SessionStatus::AwaitingPermission,
        ),
        entry("a3", Some("spike-sse"), "/work/buran", SessionStatus::Idle),
        entry(
            "b1",
            Some("migration-plan"),
            "/work/pomnu",
            SessionStatus::TurnDone,
        ),
    ]
}

fn groups(entries: &[SessionEntry]) -> Vec<(PathBuf, Vec<usize>)> {
    let mut groups: Vec<(PathBuf, Vec<usize>)> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        match groups.iter_mut().find(|(c, _)| c == &e.cwd) {
            Some((_, idxs)) => idxs.push(i),
            None => groups.push((e.cwd.clone(), vec![i])),
        }
    }
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    groups
}

#[test]
fn layout_groups_projects_and_sessions() {
    let es = entries();
    let rows = layout_overview(&es, &groups(&es), &HashSet::new());
    // 2 project headers + 4 session rows.
    assert_eq!(rows.len(), 6);
    // Projects sorted: /work/buran before /work/pomnu.
    assert_eq!(rows[0].label, "buran  (/work/buran)");
    assert_eq!(
        rows[0].kind,
        RowKind::Project {
            cwd: PathBuf::from("/work/buran"),
            expanded: true
        }
    );
    // Session rows follow their header, in entry order.
    assert_eq!(rows[1].label, "refactor-auth");
    assert_eq!(rows[3].label, "spike-sse");
    assert_eq!(
        rows[4].kind,
        RowKind::Project {
            cwd: PathBuf::from("/work/pomnu"),
            expanded: true
        }
    );
    assert_eq!(rows[5].label, "migration-plan");
}

#[test]
fn badges_map_from_status() {
    let es = entries();
    let rows = layout_overview(&es, &groups(&es), &HashSet::new());
    assert_eq!(rows[1].badge, Some("●")); // streaming
    assert_eq!(rows[2].badge, Some("⏸")); // awaiting permission
    assert_eq!(rows[3].badge, None); // idle: no badge
    assert_eq!(rows[5].badge, Some("✓")); // turn done
    // Error rows badge as !.
    let es_err = vec![entry(
        "e1",
        Some("boom"),
        "/w",
        SessionStatus::Error("hub died".into()),
    )];
    let rows = layout_overview(&es_err, &groups(&es_err), &HashSet::new());
    assert_eq!(rows[1].badge, Some("!"));
}

#[test]
fn collapsed_project_hides_session_rows_keeps_header() {
    let es = entries();
    let mut collapsed = HashSet::new();
    collapsed.insert(PathBuf::from("/work/buran"));
    let rows = layout_overview(&es, &groups(&es), &collapsed);
    assert_eq!(rows.len(), 3, "2 headers + pomnu's one visible session");
    assert_eq!(
        rows[0].kind,
        RowKind::Project {
            cwd: PathBuf::from("/work/buran"),
            expanded: false
        }
    );
    assert!(
        rows.iter().all(|r| r.label != "refactor-auth"),
        "collapsed section's sessions hidden: {rows:?}"
    );
    assert!(rows.iter().any(|r| r.label == "migration-plan"));
}

#[test]
fn empty_overview_layouts_no_rows() {
    let es: Vec<SessionEntry> = vec![];
    let rows = layout_overview(&es, &groups(&es), &HashSet::new());
    assert!(rows.is_empty());
}

#[test]
fn render_shows_rows_cursor_and_empty_hint() {
    // Cursor on the second row.
    let es = entries();
    let rows = layout_overview(&es, &groups(&es), &HashSet::new());
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 12)).unwrap();
    terminal
        .draw(|f| render_overview(f, f.area(), &rows, 1, "~/work/buran"))
        .unwrap();
    let backend = terminal.backend();
    let screen: String = (0..12)
        .map(|y| {
            (0..90)
                .map(|x| {
                    backend
                        .buffer()
                        .cell((x, y))
                        .map(|c| c.symbol().to_string())
                        .unwrap_or(" ".into())
                })
                .collect::<String>()
        })
        .collect::<String>();
    assert!(screen.contains("buran"), "{screen}");
    assert!(screen.contains("pomnu"), "{screen}");
    assert!(screen.contains("fix-tests"), "{screen}");
    assert!(screen.contains("⏸"), "{screen}");
    // Cursor marker on row index 1 (the first session row): marker,
    // badge, label on one line.
    assert!(
        screen.contains("▸ ● refactor-auth"),
        "cursor marker: {screen}"
    );

    // Empty state: hint line instead of rows.
    let rows: Vec<OverviewRow> = vec![];
    let mut t2 = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 12)).unwrap();
    t2.draw(|f| render_overview(f, f.area(), &rows, 0, "~/work/buran"))
        .unwrap();
    let b2 = t2.backend();
    let empty: String = (0..12)
        .map(|y| {
            (0..90)
                .map(|x| {
                    b2.buffer()
                        .cell((x, y))
                        .map(|c| c.symbol().to_string())
                        .unwrap_or(" ".into())
                })
                .collect::<String>()
        })
        .collect::<String>();
    assert!(empty.contains("no sessions"), "{empty}");
    assert!(empty.contains("press n"), "{empty}");
}
