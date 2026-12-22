//! Picker rendering on ratatui's TestBackend (same offscreen pattern as
//! `transcript_render.rs`): rows carry title/age/dir, selection marker,
//! hidden-count footer, empty-state line, and the 12-row scroll window.
//! The picker is a ratcn modal layer with a `List` — the cursor is keyed
//! by session id (`Picker::focused`), and wrap is app-level (ratcn's
//! linear navigation stays at the edges). Pure view — no client.

use buran_tui::sessions::SessionRow;
use buran_tui::ui::{App, Picker};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratcn::Theme;
use ratcn::runtime::Ratcn;

fn row(id: &str, title: Option<&str>, cwd: &str) -> SessionRow {
    SessionRow {
        id: id.into(),
        title: title.map(str::to_owned),
        started_at: Some("2026-11-12T00:00:00Z".parse().unwrap()),
        cwd: cwd.into(),
        archived: false,
    }
}

fn archived_row(id: &str, title: Option<&str>, cwd: &str) -> SessionRow {
    SessionRow {
        archived: true,
        ..row(id, title, cwd)
    }
}

fn render_to_string(app: &mut App, width: u16, height: u16) -> String {
    let mut ratcn: Ratcn<App, buran_tui::ui::Msg> = Ratcn::new();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            let _ =
                buran_tui::ui::draw(frame, frame.area(), app, &mut ratcn, &Theme::default_dark());
        })
        .unwrap();
    let backend = terminal.backend();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| {
                    backend
                        .buffer()
                        .cell((x, y))
                        .map(|c| c.symbol())
                        .unwrap_or(" ")
                })
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn picker_lists_rows_with_marker_and_hidden_count() {
    let mut app = App {
        picker: Some(Picker {
            rows: vec![
                row("b", Some("newer question"), "/proj"),
                row("a", None, "/proj"),
            ],
            hidden: 2,
            ..Picker::default()
        }),
        ..App::default()
    };
    let screen = render_to_string(&mut app, 90, 16);
    assert!(screen.contains("newer question"), "{screen}");
    assert!(
        screen.contains("(empty)"),
        "titleless row renders a marker: {screen}"
    );
    assert!(screen.contains("2 more in other directories"), "{screen}");
    assert!(screen.contains("proj"), "cwd tail visible: {screen}");
}

#[test]
fn picker_marks_the_focused_row() {
    // Cursor parked on "a" (second row); exactly one cursor marker and it
    // sits on that row. The cursor shows because the modal layer takes
    // focus, so the List paints focused.
    let mut app = App {
        picker: Some(Picker {
            rows: vec![
                row("b", Some("first"), "/proj"),
                row("a", Some("second"), "/proj"),
            ],
            hidden: 0,
            focused: Some("a".into()),
            ..Picker::default()
        }),
        ..App::default()
    };
    let screen = render_to_string(&mut app, 90, 16);
    let marker_lines: Vec<_> = screen.lines().filter(|l| l.contains(" > ")).collect();
    assert!(
        screen.matches(" > ").count() == 1,
        "exactly one cursor marker: {screen}"
    );
    let marker_line = marker_lines.first().expect("marker exists");
    assert!(
        marker_line.contains("second"),
        "marker sits on focused row: {screen}"
    );
}

#[test]
fn picker_selection_wraps_circularly() {
    let mut picker = Picker {
        rows: vec![
            row("a", Some("first"), "/proj"),
            row("b", Some("second"), "/proj"),
            row("c", Some("third"), "/proj"),
        ],
        ..Picker::default()
    };
    // No cursor yet: reads as the first row, so Up wraps to the last.
    picker.move_focus(-1, 0);
    assert_eq!(
        picker.focused_id().as_deref(),
        Some("c"),
        "Up on the first row wraps to the last"
    );
    picker.move_focus(1, 0);
    assert_eq!(
        picker.focused_id().as_deref(),
        Some("a"),
        "Down wraps back to the first"
    );
}

#[test]
fn picker_scrolls_window_to_keep_selection_visible() {
    // 15 rows render into a 12-row window; parking the cursor on the last
    // row must scroll the window so the cursor is visible (the first rows
    // scroll out). The scroll offset is the second half of the
    // PickerFocused message, so set both like the List would.
    let mut app = App {
        picker: Some(Picker {
            rows: (0..15)
                .map(|i| row(&format!("s{i}"), Some(&format!("t{i}")), "/proj"))
                .collect(),
            focused: Some("s14".into()),
            scroll_offset: 3, // 15 - 12: the last full page
            ..Picker::default()
        }),
        ..App::default()
    };
    let screen = render_to_string(&mut app, 90, 30);
    assert!(
        screen.contains("t14"),
        "last row visible in window: {screen}"
    );
    assert!(
        !screen.contains(" t0  "),
        "rows scrolled off above the window: {screen}"
    );
}

#[test]
fn picker_keyboard_navigation_scrolls_the_window() {
    // The real flow: Up/Down are intercepted app-side (on_key -> move_focus,
    // which resets the app-owned offset to 0) and the picker List declares
    // no `.scroll(...)` binding — ratcn owns the window internally and
    // scrolls the cursor back into view at declare time. This pins that
    // behavior: 14 Downs through on_key must land the cursor on the last
    // row of a 15-row catalog and scroll the first rows out of the window.
    use buran_tui::ui::{Action, Msg};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = App {
        picker: Some(Picker {
            rows: (0..15)
                .map(|i| row(&format!("s{i}"), Some(&format!("t{i}")), "/proj"))
                .collect(),
            ..Picker::default()
        }),
        ..App::default()
    };
    let mut ratcn: Ratcn<App, Msg> = Ratcn::new();
    let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
    for _ in 0..14 {
        assert!(matches!(app.on_key(&mut ratcn, down), Action::None));
    }
    assert_eq!(
        app.picker.as_ref().unwrap().focused_id().as_deref(),
        Some("s14")
    );
    let screen = render_to_string(&mut app, 90, 30);
    assert!(
        screen.contains("t14"),
        "focused row visible after navigation: {screen}"
    );
    assert!(
        !screen.contains(" t0  "),
        "first rows scrolled out of the 12-row window: {screen}"
    );

    // And back up: one Up from the bottom keeps the cursor in view without
    // jumping the window back to the top.
    let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
    assert!(matches!(app.on_key(&mut ratcn, up), Action::None));
    assert_eq!(
        app.picker.as_ref().unwrap().focused_id().as_deref(),
        Some("s13")
    );
    let screen = render_to_string(&mut app, 90, 30);
    assert!(
        screen.contains("t13"),
        "cursor visible moving back up: {screen}"
    );
    assert!(
        !screen.contains(" t0  "),
        "window did not snap back to the top: {screen}"
    );
}

#[test]
fn picker_marks_archived_rows() {
    let mut app = App {
        picker: Some(Picker {
            rows: vec![
                row("b", Some("live one"), "/proj"),
                archived_row("a", Some("old friend"), "/proj"),
            ],
            hidden: 0,
            ..Picker::default()
        }),
        ..App::default()
    };
    let screen = render_to_string(&mut app, 90, 16);
    assert!(screen.contains("live one"), "{screen}");
    assert!(
        screen.contains("[archived]") && screen.contains("old friend"),
        "archived row shows its tag: {screen}"
    );
}

#[test]
fn empty_picker_says_so() {
    let mut app = App {
        picker: Some(Picker::default()),
        ..App::default()
    };
    let screen = render_to_string(&mut app, 90, 16);
    assert!(screen.contains("no sessions in this directory"), "{screen}");
}

#[test]
fn picker_blocked_while_streaming() {
    // Ctrl-R with a turn in flight must NOT open the picker: a switch
    // mid-turn would race the in-flight prompt. The guard sits in
    // `on_key`, before the surface sees the key.
    use buran_tui::ui::{Action, Msg};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = App {
        streaming: true,
        ..App::default()
    };
    let mut ratcn: Ratcn<App, Msg> = Ratcn::new();
    let area = ratatui::layout::Rect::new(0, 0, 80, 24);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    ratcn.render_into(
        &mut buffer,
        area,
        &app,
        &Theme::default_dark(),
        buran_tui::ui::declare_input_field,
    );
    let action = app.on_key(
        &mut ratcn,
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
    );
    assert!(matches!(action, Action::None));
    assert!(app.picker.is_none(), "no picker while streaming");
}
