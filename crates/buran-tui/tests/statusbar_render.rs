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

/// Renders a minimal frame with the [`StatusBar`] widget alone and walks
/// the status row's columns through `status_block_at`, asserting each
/// visible block label's first column resolves to the right variant and
/// the gaps (between the runs, other rows) return None.
mod hit_test {
    use buran_tui::ui::{App, SessionInfo, StatusBar, StatusBlock, status_block_at};
    use ratatui::widgets::Widget;

    #[allow(clippy::field_reassign_with_default)]
    fn fixture() -> (App, Option<SessionInfo>) {
        let mut app = App::default();
        app.session_info = Some(SessionInfo {
            cwd: "/w".into(),
            model: Some("m".into()),
            context_used: Some(12800),
            context_size: 128_000,
        });
        let info = app.session_info.clone();
        (app, info)
    }

    fn row_text(area: ratatui::layout::Rect, app: &App, info: &Option<SessionInfo>) -> Vec<char> {
        // The buffer must cover `area.y`, so the terminal is as tall as
        // the row plus one; the widget itself still renders only its rect.
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(
            area.width + area.x,
            area.y + 1,
        ))
        .unwrap();
        terminal
            .draw(|f| {
                StatusBar::new(app, info).render(area, f.buffer_mut());
            })
            .unwrap();
        (0..area.width + area.x)
            .map(|x| {
                terminal
                    .backend()
                    .buffer()
                    .cell((x, area.y))
                    .map(|c| c.symbol().to_string())
                    .unwrap_or_else(|| " ".into())
                    .chars()
                    .next()
                    .unwrap()
            })
            .collect()
    }

    fn first_col(row: &[char], needle: &str) -> usize {
        let chars: Vec<char> = needle.chars().collect();
        row.windows(chars.len())
            .position(|w| w == chars)
            .expect("needle visible on the row")
    }

    #[test]
    fn blocks_resolve_on_the_status_row() {
        let (app, info) = fixture();
        let area = ratatui::layout::Rect::new(5, 7, 80, 1);
        let row = row_text(area, &app, &info);

        let at = |x: u16, y: u16| status_block_at(&app, &info, area, x, y);

        // Left run: the "ready" state block, first column. `first_col`
        // indexes the buffer, whose x origin equals the widget's.
        println!("row|{}|", row.iter().collect::<String>());
        assert_eq!(
            at(first_col(&row, "ready") as u16, area.y),
            Some(StatusBlock::Turn)
        );
        // Right run: cwd, model, context — their first columns resolve,
        // and each stays pinned to the right edge in render order.
        let ctx_col = first_col(&row, "10.0%/128k");
        let model_col = first_col(&row, "m ");
        let cwd_col = first_col(&row, "/w ");
        assert_eq!(at(cwd_col as u16, area.y), Some(StatusBlock::Cwd));
        assert_eq!(at(model_col as u16, area.y), Some(StatusBlock::Model));
        assert_eq!(at(ctx_col as u16, area.y), Some(StatusBlock::Context));
        assert!(
            cwd_col < model_col && model_col < ctx_col,
            "right blocks pack from the right edge: cwd/model/context"
        );
    }

    #[test]
    fn gaps_and_other_rows_miss() {
        let (app, info) = fixture();
        let area = ratatui::layout::Rect::new(0, 0, 80, 1);
        let row = row_text(area, &app, &info);

        // The gap between the left run's end and the cwd block's start.
        let turn_end = first_col(&row, "ready") + "ready (Esc: overview) ".chars().count();
        let cwd_start = first_col(&row, "/w ");
        assert!(turn_end < cwd_start, "a gap exists between the runs");
        let gap = turn_end + (cwd_start - turn_end) / 2;
        assert_eq!(status_block_at(&app, &info, area, gap as u16, 0), None);

        // Any other row misses, right of the widget, and past its edge.
        assert_eq!(status_block_at(&app, &info, area, 40, 1), None);
        assert_eq!(status_block_at(&app, &info, area, 90, 0), None);
        assert_eq!(status_block_at(&app, &info, area, 0, 2), None);
    }

    #[test]
    fn no_session_info_leaves_only_the_turn_block() {
        let app = App::default();
        let info: Option<SessionInfo> = None;
        let area = ratatui::layout::Rect::new(0, 0, 80, 1);
        let row = row_text(area, &app, &info);
        assert_eq!(
            status_block_at(&app, &info, area, first_col(&row, "ready") as u16, 0),
            Some(StatusBlock::Turn)
        );
        // No right run: past the left run's text is a gap.
        let turn_end = first_col(&row, "ready") + "ready (Esc: overview) ".chars().count();
        assert_eq!(status_block_at(&app, &info, area, turn_end as u16, 0), None);
    }
}
