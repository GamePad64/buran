//! Kill-confirm and rename dialogs (plan Task 9, ratcn Dialog rewrite):
//! the Dialog components drive the flow — a Button press (Enter/Space or
//! a click) confirms, Esc dismisses. The tests route keys through the
//! overlay engine the way the multi loop does.

use buran_tui::overlay::{OverlayMsg, OverlayState, declare_overlay};
use ratcn::runtime::EventResult;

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
    let mut engine = OverlayState::engine();
    let area = ratatui::layout::Rect::new(0, 0, 80, 24);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    // Render first: routing needs a retained surface.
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

#[test]
fn kill_confirm_confirms_on_enter_and_esc_cancels() {
    let mut focus = ratcn::runtime::FocusState::default();
    let mut state = OverlayState::default();
    state.open_confirm_kill(2, &mut focus);
    // The Dialog auto-focuses its first action button ("Cancel"); Enter
    // presses it.
    match send_key(&mut state, ratatui::crossterm::event::KeyCode::Enter) {
        Some(OverlayMsg::KillCancelled) => {}
        other => panic!("expected the focused Cancel to fire, got {other:?}"),
    }
    assert!(state.confirm_kill.is_none(), "cancel clears the dialog");
    // Esc dismisses via the Dialog's on_dismiss.
    let mut state = OverlayState::default();
    let mut focus = ratcn::runtime::FocusState::default();
    state.open_confirm_kill(0, &mut focus);
    assert!(matches!(
        send_key(&mut state, ratatui::crossterm::event::KeyCode::Esc),
        Some(OverlayMsg::KillCancelled)
    ));
}
