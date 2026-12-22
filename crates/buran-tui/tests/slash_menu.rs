//! Slash-command completion menu: key mapping (open, filter, complete,
//! close) and rendering. Pure view — no client; the registry arrives as
//! `App.commands`, the way the event loop stores the announcement. Keys
//! route through `App::on_key` with the ratcn runtime, exactly as the
//! event loop drives it.

use buran_tui::ui::{Action, App, CommandRow, Msg};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratcn::Theme;
use ratcn::runtime::Ratcn;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::empty())
}

/// One key on the runtime path: the tree is declared into a scratch
/// buffer first, so routing sees the same surface `draw` paints.
fn send_key(app: &mut App, ratcn: &mut Ratcn<App, Msg>, key: KeyEvent) -> Action {
    let area = ratatui::layout::Rect::new(0, 0, 80, 24);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    ratcn.render_into(&mut buffer, area, app, &Theme::default_dark(), |ctx| {
        buran_tui::ui::declare_input_field(ctx);
    });
    app.on_key(ratcn, key)
}

fn type_text(app: &mut App, ratcn: &mut Ratcn<App, Msg>, text: &str) {
    for ch in text.chars() {
        send_key(app, ratcn, key(KeyCode::Char(ch)));
    }
}

fn app_with_registry() -> App {
    App {
        commands: vec![
            CommandRow {
                name: "compact".into(),
                description: "Compact the conversation".into(),
            },
            CommandRow {
                name: "commit".into(),
                description: "Commit changes".into(),
            },
        ],
        ..App::default()
    }
}

#[test]
fn slash_on_empty_input_opens_the_menu() {
    let mut app = app_with_registry();
    let mut ratcn = Ratcn::new();
    let action = send_key(&mut app, &mut ratcn, key(KeyCode::Char('/')));
    assert!(matches!(action, Action::None));
    assert_eq!(app.submitted_text(), "/");
    assert_eq!(app.menu_selected, Some(0));
    assert_eq!(app.menu_rows_filtered().len(), 2, "empty query = all rows");
}

#[test]
fn typing_narrows_rows_to_the_prefix() {
    let mut app = app_with_registry();
    let mut ratcn = Ratcn::new();
    type_text(&mut app, &mut ratcn, "/co");
    let rows = app.menu_rows_filtered();
    assert_eq!(rows.len(), 2, "both commands start with 'co'");
    type_text(&mut app, &mut ratcn, "m");
    // Both "compact" and "commit" start with "com"; narrowing to one
    // needs a fifth char.
    let rows = app.menu_rows_filtered();
    assert_eq!(rows.len(), 2);
    type_text(&mut app, &mut ratcn, "p");
    let rows = app.menu_rows_filtered();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "compact");
}

#[test]
fn query_matching_nothing_closes_the_menu() {
    let mut app = app_with_registry();
    let mut ratcn = Ratcn::new();
    type_text(&mut app, &mut ratcn, "/z");
    assert_eq!(app.menu_selected, None, "no match = no menu");
    assert_eq!(app.submitted_text(), "/z");
}

#[test]
fn tab_completes_the_selected_command_and_closes() {
    let mut app = app_with_registry();
    let mut ratcn = Ratcn::new();
    send_key(&mut app, &mut ratcn, key(KeyCode::Char('/')));
    send_key(&mut app, &mut ratcn, key(KeyCode::Down)); // select "commit"
    let action = send_key(&mut app, &mut ratcn, key(KeyCode::Tab));
    assert!(matches!(action, Action::None));
    assert_eq!(app.submitted_text(), "/commit");
    assert_eq!(app.menu_selected, None);
}

#[test]
fn esc_closes_the_menu_without_changing_input() {
    let mut app = app_with_registry();
    let mut ratcn = Ratcn::new();
    send_key(&mut app, &mut ratcn, key(KeyCode::Char('/')));
    send_key(&mut app, &mut ratcn, key(KeyCode::Esc));
    assert_eq!(app.menu_selected, None);
    assert_eq!(app.submitted_text(), "/");
}

#[test]
fn slash_without_a_registry_just_types() {
    let mut app = App::default(); // no commands
    let mut ratcn = Ratcn::new();
    send_key(&mut app, &mut ratcn, key(KeyCode::Char('/')));
    assert_eq!(
        app.menu_selected, None,
        "old agent: no announcement, no menu"
    );
    assert_eq!(app.submitted_text(), "/");
}

#[test]
fn menu_renders_rows_with_marker() {
    let mut app = app_with_registry();
    let mut ratcn = Ratcn::new();
    send_key(&mut app, &mut ratcn, key(KeyCode::Char('/')));
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
    terminal
        .draw(|frame| {
            buran_tui::ui::draw(
                frame,
                frame.area(),
                &mut app,
                &mut ratcn,
                &Theme::default_dark(),
            );
        })
        .unwrap();
    let backend = terminal.backend();
    let screen: String = (0..12)
        .map(|y| {
            (0..80)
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
        .join("\n");
    assert!(screen.contains("/compact"), "{screen}");
    assert!(screen.contains("Compact the conversation"), "{screen}");
    assert!(screen.contains(" > "), "selected row marked: {screen}");
}

/// The menu must render EVERY filtered row: the agent's registry grew to
/// four commands and a fixed two-row band silently hid `/skills` and
/// `/mcp` (regression pinned here).
#[test]
fn menu_renders_all_rows_not_just_two() {
    let mut app = App {
        commands: vec![
            CommandRow {
                name: "compact".into(),
                description: "Compact".into(),
            },
            CommandRow {
                name: "tools".into(),
                description: "List tools".into(),
            },
            CommandRow {
                name: "skills".into(),
                description: "List skills".into(),
            },
            CommandRow {
                name: "mcp".into(),
                description: "List MCP servers".into(),
            },
        ],
        ..App::default()
    };
    let mut ratcn = Ratcn::new();
    send_key(&mut app, &mut ratcn, key(KeyCode::Char('/')));
    let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
    terminal
        .draw(|frame| {
            buran_tui::ui::draw(
                frame,
                frame.area(),
                &mut app,
                &mut ratcn,
                &Theme::default_dark(),
            );
        })
        .unwrap();
    let backend = terminal.backend();
    let screen: String = (0..14)
        .map(|y| {
            (0..80)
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
        .join("\n");
    for name in ["compact", "tools", "skills", "mcp"] {
        assert!(screen.contains(&format!("/{name}")), "{screen}");
    }
}

#[test]
fn left_right_edit_even_while_menu_is_open() {
    // Arrow Left/Right stay free for text editing when the completion
    // menu is open: only Up/Down/Tab/Esc are menu keys.
    let mut app = app_with_registry();
    let mut ratcn = Ratcn::new();
    type_text(&mut app, &mut ratcn, "/c");
    let (_, col) = app.input_state.cursor();
    assert_eq!(col, 2); // after "/c"

    send_key(&mut app, &mut ratcn, key(KeyCode::Left));
    let (_, col) = app.input_state.cursor();
    assert_eq!(col, 1, "Left edits the line, not the menu");
    send_key(&mut app, &mut ratcn, key(KeyCode::Char('x')));
    assert_eq!(app.submitted_text(), "/xc");
    send_key(&mut app, &mut ratcn, key(KeyCode::Right));
    let (_, col) = app.input_state.cursor();
    assert_eq!(col, 3);
    // Backspace at end-of-line deletes the char before the cursor —
    // readline parity, no menu interference.
    send_key(&mut app, &mut ratcn, key(KeyCode::Backspace));
    assert_eq!(app.submitted_text(), "/x");
}

#[test]
fn input_row_renders_prompt_and_text() {
    let mut app = App::default();
    let mut ratcn = Ratcn::new();
    type_text(&mut app, &mut ratcn, "ab");
    let mut terminal = Terminal::new(TestBackend::new(20, 5)).unwrap();
    terminal
        .draw(|frame| {
            buran_tui::ui::draw(
                frame,
                frame.area(),
                &mut app,
                &mut ratcn,
                &Theme::default_dark(),
            );
        })
        .unwrap();
    let backend = terminal.backend();
    // The input row sits between the two border lines (three rows up from
    // the bottom: status, border, input).
    let row: String = (0..20)
        .map(|x| {
            backend
                .buffer()
                .cell((x, 2))
                .map(|c| c.symbol())
                .unwrap_or(" ")
        })
        .collect::<String>();
    assert!(row.starts_with("❯ ab"), "{row:?}");
}

#[test]
fn input_row_keeps_the_query_while_menu_is_open() {
    // The field is undeclared while the menu is up (the menu's List holds
    // focus); the app-side input row must still paint the typed query, or
    // the line goes blank and flickers when a narrowed menu closes.
    let mut app = app_with_registry();
    let mut ratcn = Ratcn::new();
    type_text(&mut app, &mut ratcn, "/co");
    assert_eq!(app.menu_selected, Some(0));
    let mut terminal = Terminal::new(TestBackend::new(20, 5)).unwrap();
    terminal
        .draw(|frame| {
            buran_tui::ui::draw(
                frame,
                frame.area(),
                &mut app,
                &mut ratcn,
                &Theme::default_dark(),
            );
        })
        .unwrap();
    let backend = terminal.backend();
    let row: String = (0..20)
        .map(|x| {
            backend
                .buffer()
                .cell((x, 2))
                .map(|c| c.symbol())
                .unwrap_or(" ")
        })
        .collect::<String>();
    assert!(row.starts_with("❯ /co"), "{row:?}");
}

#[test]
fn frozen_input_renders_while_modal_is_up() {
    // The permission modal owns the keyboard; the draft stays visible in
    // dim gray (the field is not declared that frame, the app paints it).
    let mut app = App::default();
    let mut ratcn = Ratcn::new();
    type_text(&mut app, &mut ratcn, "draft");
    app.question = Some(buran_tui::acp_client::PermissionQuestion::for_render_test(
        "tool",
    ));
    // Tall enough that the centered modal (7 rows) leaves the input row
    // (second from the bottom) uncovered.
    let mut terminal = Terminal::new(TestBackend::new(40, 24)).unwrap();
    terminal
        .draw(|frame| {
            buran_tui::ui::draw(
                frame,
                frame.area(),
                &mut app,
                &mut ratcn,
                &Theme::default_dark(),
            );
        })
        .unwrap();
    let backend = terminal.backend();
    let row: String = (0..40)
        .map(|x| {
            backend
                .buffer()
                .cell((x, 21))
                .map(|c| c.symbol())
                .unwrap_or(" ")
        })
        .collect::<String>();
    assert!(row.starts_with("❯ draft"), "{row:?}");
}
