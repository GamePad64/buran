//! Kill-confirm and inline-rename logic (plan Task 9): both are pure
//! state machines on the multi loop's view side — kill asks once
//! (Enter confirms, Esc cancels), rename commits on Enter.

use buran_tui::multi::{ConfirmKill, RenameInput};

#[test]
fn kill_confirm_shows_then_confirms() {
    let mut k = ConfirmKill::new(2);
    assert_eq!(k.session_index(), 2, "targets the right session");
    assert_eq!(
        k.on_key(key(K::Enter)),
        buran_tui::multi::ConfirmOutcome::Kill(2)
    );
    // Esc cancels.
    let mut k = ConfirmKill::new(0);
    assert_eq!(
        k.on_key(key(K::Esc)),
        buran_tui::multi::ConfirmOutcome::Cancel
    );
    // Any other key is a no-op (the modal owns the keyboard while open).
    let mut k = ConfirmKill::new(1);
    assert_eq!(
        k.on_key(key(K::Char('x'))),
        buran_tui::multi::ConfirmOutcome::Pending
    );
}

#[test]
fn rename_commits_with_enter_and_cancels_with_esc() {
    let mut r = RenameInput::new(1, "old title");
    r.on_key(key(K::Char('n')));
    r.on_key(key(K::Char('e')));
    r.on_key(key(K::Char('w')));
    match r.on_key(key(K::Enter)) {
        buran_tui::multi::RenameOutcome::Commit { index, title } => {
            assert_eq!(index, 1);
            assert_eq!(
                title, "old titlenew",
                "typed text appends to the current title"
            );
        }
        other => panic!("expected Commit, got {other:?}"),
    }
    // Esc cancels whatever was typed.
    let mut r = RenameInput::new(3, "keep");
    r.on_key(key(K::Char('x')));
    assert_eq!(
        r.on_key(key(K::Esc)),
        buran_tui::multi::RenameOutcome::Cancel
    );
    // Backspace trims.
    let mut r = RenameInput::new(0, "ab");
    r.on_key(key(K::Backspace));
    match r.on_key(key(K::Enter)) {
        buran_tui::multi::RenameOutcome::Commit { title, .. } => assert_eq!(title, "a"),
        other => panic!("expected Commit, got {other:?}"),
    }
}

#[derive(Clone, Copy)]
enum K {
    Enter,
    Esc,
    Char(char),
    Backspace,
}

fn key(code: K) -> ratatui::crossterm::event::KeyEvent {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let k = match code {
        K::Enter => KeyCode::Enter,
        K::Esc => KeyCode::Esc,
        K::Char(c) => KeyCode::Char(c),
        K::Backspace => KeyCode::Backspace,
    };
    KeyEvent::new(k, KeyModifiers::empty())
}
