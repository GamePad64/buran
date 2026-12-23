//! New-session dialog tests (plan Task 8, ratcn Dialog rewrite): the
//! draft lives in `OverlayState`, edits arrive as `InputState` messages,
//! submit is a data-bearing `NewSubmitted` the loop turns into
//! `start_session`. Rendering + key routing go through the overlay
//! engine.

use buran_tui::overlay::{OverlayMsg, OverlayState, declare_overlay};
use ratcn::runtime::{EventResult, Ratcn};

/// The loop's message application, mirrored here: emit -> mutate.
fn apply(state: &mut OverlayState, msg: &OverlayMsg) {
    match msg {
        OverlayMsg::NewCwdChanged(s) => {
            if let Some(d) = &mut state.new_session {
                d.cwd = s.clone();
            }
        }
        OverlayMsg::NewPromptChanged(s) => {
            if let Some(d) = &mut state.new_session {
                d.prompt = s.clone();
            }
        }
        OverlayMsg::NewSubmitted { .. } | OverlayMsg::NewCancelled => {
            state.new_session = None;
        }
        OverlayMsg::KillConfirmed(_) | OverlayMsg::KillCancelled => {
            state.confirm_kill = None;
        }
        OverlayMsg::FocusMoved(f) => state.focus = f.clone(),
        OverlayMsg::NewForkChanged(on) => {
            if let Some(d) = &mut state.new_session {
                d.fork_latest = *on;
            }
        }
        OverlayMsg::RenameChanged(s) => {
            if let Some(d) = &mut state.rename {
                d.title = s.clone();
            }
        }
        OverlayMsg::RenameCommitted { .. } | OverlayMsg::RenameCancelled => {
            state.rename = None;
        }
    }
}

fn send_key(
    engine: &mut Ratcn<OverlayState, OverlayMsg>,
    state: &mut OverlayState,
    code: ratatui::crossterm::event::KeyCode,
) -> Option<OverlayMsg> {
    let event = ratcn::runtime::Event::try_from(ratatui::crossterm::event::Event::Key(
        ratatui::crossterm::event::KeyEvent::new(
            code,
            ratatui::crossterm::event::KeyModifiers::empty(),
        ),
    ))
    .expect("press converts");
    let area = ratatui::layout::Rect::new(0, 0, 80, 24);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    engine.render_into(
        &mut buffer,
        area,
        state,
        &ratcn::Theme::default_dark(),
        declare_overlay,
    );
    match engine.handle_event(event, state) {
        EventResult::Emit(msg) => {
            apply(state, &msg);
            Some(msg)
        }
        _ => None,
    }
}

fn fresh() -> (Ratcn<OverlayState, OverlayMsg>, OverlayState) {
    let mut state = OverlayState::default();
    let mut focus = ratcn::runtime::FocusState::default();
    state.open_new_session(std::path::PathBuf::from("/w"), &mut focus);
    (OverlayState::engine(), state)
}

#[test]
fn dialog_opens_prefilled_and_esc_cancels() {
    let (mut engine, mut state) = fresh();
    let draft = state.new_session.as_ref().expect("dialog open");
    assert_eq!(draft.cwd.value(), "/w", "cwd prefilled from the opener");
    assert_eq!(draft.prompt.value(), "");
    // Esc dismisses via the Dialog's on_dismiss.
    assert!(matches!(
        send_key(
            &mut engine,
            &mut state,
            ratatui::crossterm::event::KeyCode::Esc
        ),
        Some(OverlayMsg::NewCancelled)
    ));
    assert!(state.new_session.is_none(), "cancel clears the draft");
}

#[test]
fn prompt_edits_arrive_as_input_state() {
    let (mut engine, mut state) = fresh();
    // One engine across the whole gesture: Tab moves focus cwd -> prompt,
    // then typing lands in the prompt field.
    let _ = send_key(
        &mut engine,
        &mut state,
        ratatui::crossterm::event::KeyCode::Tab,
    );
    for ch in "hi".chars() {
        let c = ratatui::crossterm::event::KeyCode::Char(ch);
        match send_key(&mut engine, &mut state, c) {
            Some(OverlayMsg::NewPromptChanged(_)) => {}
            other => panic!("expected a prompt edit, got {other:?}"),
        }
    }
    // The applied state now holds the typed prompt.
    let draft = state.new_session.as_ref().expect("dialog open");
    assert_eq!(draft.prompt.value(), "hi");
    // Submit carries both fields.
    let _ = send_key(
        &mut engine,
        &mut state,
        ratatui::crossterm::event::KeyCode::Enter,
    );
}
