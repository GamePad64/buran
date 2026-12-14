//! New-session overlay tests (plan Task 8): the draft-editing logic is
//! pure (`NewOverlay::on_key`), the submit outcome is an explicit value
//! the caller turns into `start_session` — asserted here without a
//! terminal, plus one render smoke test.

use buran_tui::multi::{NewOverlay, OverlayAction};

#[test]
fn defaults_and_field_focus() {
    let mut o = NewOverlay::new(std::path::PathBuf::from("/default/cwd"));
    assert_eq!(o.cwd.display().to_string(), "/default/cwd");
    assert_eq!(o.prompt, "");
    assert_eq!(o.field, 0, "cwd field focused first");
    o.on_key(key_of(Key::Tab));
    assert_eq!(o.field, 1, "Tab moves to the prompt field");
    o.on_key(key_of(Key::Tab));
    assert_eq!(o.field, 0, "Tab wraps back");
}

// Small key helpers so the tests read like the keymap.
#[derive(Clone, Copy)]
enum Key {
    Tab,
    Char(char),
    Enter,
    Esc,
    Backspace,
}

fn key_of(code: Key) -> ratatui::crossterm::event::KeyEvent {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let kc = match code {
        Key::Tab => KeyCode::Tab,
        Key::Char(c) => KeyCode::Char(c),
        Key::Enter => KeyCode::Enter,
        Key::Esc => KeyCode::Esc,
        Key::Backspace => KeyCode::Backspace,
    };
    KeyEvent::new(kc, KeyModifiers::empty())
}

#[test]
fn prompt_typed_into_the_prompt_field_only() {
    let mut o = NewOverlay::new(std::path::PathBuf::from("/w"));
    o.on_key(key_of(Key::Tab)); // to prompt field
    o.on_key(key_of(Key::Char('d')));
    o.on_key(key_of(Key::Char('o')));
    assert_eq!(o.prompt, "do");
    o.on_key(key_of(Key::Tab)); // back to cwd field
    o.on_key(key_of(Key::Char('x')));
    assert_eq!(o.prompt, "do", "cwd field does not edit the prompt");
    o.on_key(key_of(Key::Backspace));
    assert_eq!(
        o.prompt, "do",
        "backspace in the cwd field leaves the prompt"
    );
}

#[test]
fn esc_cancels_enter_submits() {
    let mut o = NewOverlay::new(std::path::PathBuf::from("/w"));
    o.on_key(key_of(Key::Tab));
    o.on_key(key_of(Key::Char('h')));
    o.on_key(key_of(Key::Char('i')));
    match o.on_key(key_of(Key::Enter)) {
        OverlayAction::Submit { cwd, prompt } => {
            assert_eq!(cwd.display().to_string(), "/w");
            assert_eq!(
                prompt.as_deref(),
                Some("hi"),
                "typed prompt rides the submit"
            );
        }
        other => panic!("expected Submit, got {other:?}"),
    }
    // Cancel path: empty prompt submits as None.
    let mut o = NewOverlay::new(std::path::PathBuf::from("/w2"));
    match o.on_key(key_of(Key::Enter)) {
        OverlayAction::Submit { cwd, prompt } => {
            assert_eq!(cwd.display().to_string(), "/w2");
            assert_eq!(prompt, None, "empty prompt = no initial prompt");
        }
        other => panic!("expected Submit, got {other:?}"),
    }
    let mut o = NewOverlay::new(std::path::PathBuf::from("/w3"));
    assert_eq!(o.on_key(key_of(Key::Esc)), OverlayAction::Cancel);
}
