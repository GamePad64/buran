//! Tab bar render tests (ratcn Tabs rewrite): one tab per session plus
//! the Overview anchor; status badges ride the labels; click selects.
//! The bar is a ratcn Tabs declared by `declare_bar` — assertions go
//! through the rendered buffer and the click path.

use buran_tui::manager::SessionStatus;
use buran_tui::overview::{BarMsg, BarState, TabBar, TabInfo, TabKind, declare_bar};
use ratcn::runtime::{Event as RtEvent, EventResult, Ratcn};

fn bar_state(titles: &[&str], selected: usize) -> BarState {
    let tabs: Vec<TabInfo> = titles
        .iter()
        .map(|t| TabInfo {
            label: (*t).to_string(),
            status: SessionStatus::Idle,
            kind: TabKind::Session,
        })
        .collect();
    BarState {
        bar: TabBar {
            tabs,
            active: selected,
            project: "~/work/buran".into(),
        },
        selected,
    }
}

fn render(state: &BarState, width: u16) -> (Ratcn<BarState, BarMsg>, String) {
    let area = ratatui::layout::Rect::new(0, 0, width, 1);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    let mut engine: Ratcn<BarState, BarMsg> = Ratcn::new();
    engine.render_into(
        &mut buf,
        area,
        state,
        &ratcn::Theme::default_dark(),
        declare_bar,
    );
    let line: String = (0..width)
        .map(|x| {
            buf.cell((x, 0))
                .map(|c| c.symbol().to_string())
                .unwrap_or_else(|| " ".into())
        })
        .collect();
    (engine, line)
}

#[test]
fn bar_shows_overview_anchor_and_session_tabs() {
    let (_, line) = render(
        &bar_state(&["Overview", "refactor-auth", "fix-tests"], 1),
        100,
    );
    assert!(line.contains("Overview"), "{line}");
    assert!(line.contains("refactor-auth"), "{line}");
    assert!(line.contains("fix-tests"), "{line}");
}

#[test]
fn status_badge_rides_the_tab_label() {
    let mut state = bar_state(&["worker"], 0);
    state.bar.tabs[0].status = SessionStatus::Streaming;
    let (_, line) = render(&state, 60);
    assert!(line.contains("●"), "streaming dot on the tab: {line}");
}

#[test]
fn click_selects_a_session_tab() {
    let (mut engine, line) = render(&bar_state(&["Overview", "alpha", "beta"], 0), 90);
    let col = line.find("beta").expect("beta visible") as u16;
    let click = |kind| {
        RtEvent::from(ratcn::runtime::MouseEvent::from(
            ratatui::crossterm::event::MouseEvent {
                kind,
                column: col + 1,
                row: 0,
                modifiers: ratatui::crossterm::event::KeyModifiers::empty(),
            },
        ))
    };
    use ratatui::crossterm::event::MouseButton as B;
    use ratatui::crossterm::event::MouseEventKind as K;
    let _ = engine.handle_event(
        click(K::Down(B::Left)),
        &bar_state(&["Overview", "alpha", "beta"], 0),
    );
    let msg = match engine.handle_event(
        click(K::Up(B::Left)),
        &bar_state(&["Overview", "alpha", "beta"], 0),
    ) {
        EventResult::Emit(msg) => msg,
        other => panic!("expected a selection, got {other:?}"),
    };
    assert_eq!(msg, BarMsg::Selected(2), "beta is session 1 (value 2)");
}
