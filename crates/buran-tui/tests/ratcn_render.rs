//! Smoke test: the ratcn runtime can declare and paint a frame on
//! TestBackend — the seam every later task depends on.
use buran_tui::ui::App;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratcn::Theme;
use ratcn::runtime::Ratcn;

#[test]
fn ratcn_renders_offscreen() {
    let mut app = App::default();
    let mut ratcn: Ratcn<App, buran_tui::ui::Msg> = Ratcn::new();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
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
    // No panic = the runtime painted through our draw fn.
}

// Task 2: the input line is a ratcn TextArea. The readline keys below run
// through the same path the event loop uses: declare the tree into a
// scratch buffer, `App::on_key`, `App::update`.

use buran_tui::ui::{Action, Msg};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

fn rt_key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, mods)
}

fn send_key(app: &mut App, ratcn: &mut Ratcn<App, Msg>, key: KeyEvent) -> Action {
    let area = ratatui::layout::Rect::new(0, 0, 80, 24);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    ratcn.render_into(&mut buffer, area, app, &Theme::default_dark(), |ctx| {
        buran_tui::ui::declare_input_field(ctx);
    });
    app.on_key(ratcn, key)
}

#[test]
fn textarea_alt_enter_inserts_newline() {
    let mut app = App::default();
    let mut ratcn = Ratcn::new();
    for ch in "one".chars() {
        send_key(
            &mut app,
            &mut ratcn,
            rt_key(KeyCode::Char(ch), KeyModifiers::NONE),
        );
    }
    send_key(
        &mut app,
        &mut ratcn,
        rt_key(KeyCode::Enter, KeyModifiers::ALT),
    );
    for ch in "two".chars() {
        send_key(
            &mut app,
            &mut ratcn,
            rt_key(KeyCode::Char(ch), KeyModifiers::NONE),
        );
    }
    assert_eq!(app.submitted_text(), "one\ntwo");
}

#[test]
fn textarea_ctrl_w_kills_prev_word() {
    let mut app = App::default();
    let mut ratcn = Ratcn::new();
    for ch in "one two".chars() {
        send_key(
            &mut app,
            &mut ratcn,
            rt_key(KeyCode::Char(ch), KeyModifiers::NONE),
        );
    }
    send_key(
        &mut app,
        &mut ratcn,
        rt_key(KeyCode::Char('w'), KeyModifiers::CONTROL),
    );
    assert_eq!(app.submitted_text(), "one ");
}
