//! Overview screen render tests (plan Task 6) on TestBackend — same
//! offscreen pattern as `picker_render.rs`. `layout_overview` is pure
//! and asserted directly; `render_overview` is asserted through the
//! backend buffer text.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use buran_tui::manager::{SessionEntry, SessionStatus};
use buran_tui::overview::{
    OverviewRow, RowKind, layout_overview, layout_overview_with_catalog, render_overview,
};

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

// --- Stored-session catalog (ADR 0016: switching lives on Overview) ---

/// Hub catalog rows: (id, cwd, title, archived). Titles fall back to the
/// id; the cwd tail names the project group.
fn catalog_refs() -> Vec<buran_tui::overview::CatalogRow<'static>> {
    vec![
        ("01a29fbb-store", "/work/buran", Some("big refactor"), true),
        ("01a29fc2-store", "/work/buran", None, true),
        ("01a29001-live", "/work/pomnu", Some("live one"), false),
    ]
}

#[test]
fn layout_appends_catalog_section_with_project_groups() {
    let es: Vec<SessionEntry> = vec![];
    let rows = layout_overview_with_catalog(&es, &groups(&es), &HashSet::new(), &catalog_refs());
    // 1 section header + 2 project headers + 3 session rows.
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[0].kind, RowKind::CatalogSection { expanded: true });
    assert_eq!(rows[0].label, "Stored sessions (3)");
    // Groups inside the catalog: /work/buran header + its 2 rows. The
    // header's cwd is NAMESPACED under the catalog section so it can
    // never collide with a live group sharing the same cwd (ratcn
    // asserts list values unique; a duplicate Project panics).
    assert_eq!(
        rows[1].kind,
        RowKind::Project {
            cwd: buran_tui::overview::catalog_group_key(Path::new("/work/buran")),
            expanded: true
        }
    );
    assert_eq!(
        rows[2].kind,
        RowKind::Catalog {
            id: "01a29fbb-store".into()
        }
    );
    assert_eq!(rows[2].label, "big refactor");
    // Untitled catalog row falls back to its id.
    assert_eq!(
        rows[3].kind,
        RowKind::Catalog {
            id: "01a29fc2-store".into()
        }
    );
    assert_eq!(rows[3].label, "01a29fc2-store");
    // Catalog rows never carry a live-status badge.
    assert_eq!(rows[2].badge, None);
    assert_eq!(rows[3].badge, None);
    // Second project group follows (namespaced like the first).
    assert_eq!(
        rows[4].kind,
        RowKind::Project {
            cwd: buran_tui::overview::catalog_group_key(Path::new("/work/pomnu")),
            expanded: true
        }
    );
    assert_eq!(rows[5].label, "live one");
}

/// A live slot and catalog rows sharing one cwd must not collide on a
/// group header: catalog group headers are namespaced under the section
/// key (catalog_group_key), so the collapsed set treats the catalog
/// group independently of the live one.
#[test]
fn live_slot_and_catalog_same_cwd_do_not_collide() {
    let es: Vec<SessionEntry> = vec![entry("hub-1", None, "/work/buran", SessionStatus::Starting)];
    let catalog: Vec<buran_tui::overview::CatalogRow<'static>> = vec![
        ("01a29fbb-store", "/work/buran", Some("big refactor"), true),
        ("01a29fc2-store", "/work/buran", None, true),
    ];
    let rows = layout_overview_with_catalog(&es, &groups(&es), &HashSet::new(), &catalog);
    let cwds: Vec<_> = rows
        .iter()
        .filter_map(|row| match &row.kind {
            RowKind::Project { cwd, .. } => Some(cwd.clone()),
            _ => None,
        })
        .collect();
    // The live group's plain cwd appears once; the catalog's namespaced
    // header is a different key and never overwrites the live collapse.
    assert!(cwds.contains(&PathBuf::from("/work/buran")));
    assert!(
        cwds.contains(&buran_tui::overview::catalog_group_key(Path::new(
            "/work/buran"
        )))
    );
}
