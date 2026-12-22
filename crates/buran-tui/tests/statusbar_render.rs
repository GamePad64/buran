use buran_tui::ui::{App, SessionInfo};
use ratcn::{Theme, runtime::Ratcn};

#[test]
#[allow(clippy::field_reassign_with_default)]
fn status_bar_right_blocks_reach_the_right_edge() {
    let mut app = App::default();
    app.session_info = Some(SessionInfo {
        cwd: "/home/workdir".into(),
        model: Some("openai/model".into()),
        context_used: Some(12800),
        context_size: 128_000,
    });
    let mut ratcn: Ratcn<App, buran_tui::ui::Msg> = Ratcn::new();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 10)).unwrap();
    terminal
        .draw(|f| {
            let _ = buran_tui::ui::draw(f, f.area(), &mut app, &mut ratcn, &Theme::default_dark());
        })
        .unwrap();
    let mut row9 = String::new();
    for y in 6..10u16 {
        let row: String = (0..80)
            .map(|x| {
                terminal
                    .backend()
                    .buffer()
                    .cell((x, y))
                    .map(|c| c.symbol().to_string())
                    .unwrap_or_else(|| " ".into())
            })
            .collect();
        println!("{y:2}|{row}|");
        if y == 9 {
            row9 = row;
        }
    }
    assert!(
        row9.contains("10.0%/128k") && row9.ends_with("%/128k"),
        "{row9}"
    );
    // probe kept as a pinned regression test
}
