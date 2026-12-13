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
        .draw(|frame| buran_tui::ui::draw(frame, &mut app, &mut ratcn, &Theme::default_dark()))
        .unwrap();
    // No panic = the runtime painted through our draw fn.
}
