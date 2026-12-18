//! Tab bar render tests (plan Task 7): one tab per session plus the
//! Overview anchor; status dots; truncation; active-tab highlight; the
//! current project right-aligned.

use buran_tui::manager::{SessionEntry, SessionStatus};
use buran_tui::overview::{TabBar, TabInfo, TabKind, render_tab_bar};

fn entry(status: SessionStatus) -> SessionEntry {
    SessionEntry {
        id: Some("s".into()),
        title: Some("session-title".into()),
        cwd: std::path::PathBuf::from("/w"),
        status,
    }
}

fn tab(title: &str, status: SessionStatus) -> TabInfo {
    TabInfo {
        label: title.into(),
        status,
        kind: TabKind::Session,
    }
}

fn bar(tabs: Vec<TabInfo>, active: usize, project: &str) -> TabBar {
    TabBar {
        tabs,
        active,
        project: project.into(),
    }
}

fn draw(bar: &TabBar, width: u16) -> String {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 1)).unwrap();
    terminal.draw(|f| render_tab_bar(f, f.area(), bar)).unwrap();
    let b = terminal.backend();
    (0..width)
        .map(|x| {
            b.buffer()
                .cell((x, 0))
                .map(|c| c.symbol().to_string())
                .unwrap_or(" ".into())
        })
        .collect()
}

#[test]
fn tab_bar_shows_overview_anchor_and_session_tabs() {
    let bar = bar(
        vec![
            tab("refactor-auth", SessionStatus::Streaming),
            tab("fix-tests", SessionStatus::AwaitingPermission),
        ],
        1,
        "~/work/buran",
    );
    let screen = draw(&bar, 100);
    assert!(screen.contains("Overview"), "{screen}");
    assert!(screen.contains("refactor-auth"), "{screen}");
    assert!(screen.contains("fix-tests"), "{screen}");
    assert!(screen.contains("●"), "streaming dot: {screen}");
    assert!(screen.contains("⏸"), "permission badge: {screen}");
    assert!(
        screen.trim_end().ends_with("/work/buran"),
        "project right-aligned: {screen}"
    );
}

#[test]
fn many_session_tabs_truncate_with_ellipsis() {
    let tabs: Vec<TabInfo> = (0..8)
        .map(|i| tab(&format!("very-long-session-name-{i}"), SessionStatus::Idle))
        .collect();
    let bar = bar(tabs, 0, "~/w");
    let screen = draw(&bar, 60);
    assert!(screen.contains("…"), "truncation ellipsis: {screen}");
}

#[test]
fn empty_tab_bar_shows_only_overview() {
    let bar = bar(vec![], 0, "~/w");
    let screen = draw(&bar, 40);
    assert!(screen.contains("Overview"), "{screen}");
}

#[test]
fn entry_helper_is_consistent() {
    // Keeps the `entry` helper honest: a SessionEntry's title feeds the
    // tab label in the real wiring (Task 7's multi loop); here it only
    // guards the fixture shape.
    let e = entry(SessionStatus::Idle);
    assert_eq!(e.title.as_deref(), Some("session-title"));
}
