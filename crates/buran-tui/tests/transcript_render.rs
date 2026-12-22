//! Transcript rendering tests on ratatui's offscreen TestBackend — no real
//! terminal. These guard the follow-mode scroll contract: the transcript
//! pane must never render empty while it has content.
//!
//! Regression: follow mode used `scroll((u16::MAX, 0))` betting on ratatui
//! clamping the offset. ratatui 0.30 with `Wrap` instead walks `next_line()`
//! once per offset row and early-returns once past the content — an
//! oversized offset rendered an EMPTY transcript (streamed replies were
//! invisible even though the protocol delivered them).

use ratatui::{Terminal, backend::TestBackend};
use ratcn::{Theme, runtime::Ratcn};

use buran_tui::ui::{App, Entry};

/// Renders one frame of the app state onto a WxH offscreen terminal and
/// returns the cell text of the transcript area.
fn screen_with(entries: Vec<Entry>, width: u16, height: u16) -> String {
    let mut app = App::default();
    for entry in entries {
        app.entries.push(entry);
    }

    let mut ratcn: Ratcn<App, buran_tui::ui::Msg> = Ratcn::new();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test backend");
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
        .expect("draw");

    let backend = terminal.backend();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| {
                    backend
                        .buffer()
                        .cell((x, y))
                        .map(|c| c.symbol())
                        .unwrap_or(" ")
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn transcript_renders_content_at_offset_zero() {
    let screen = screen_with(vec![Entry::Assistant("hello world".into())], 40, 10);
    assert!(
        screen.contains("hello world"),
        "a short transcript must be visible; got:\n{screen}"
    );
}

#[test]
fn empty_transcript_shows_the_hint_line() {
    let screen = screen_with(Vec::new(), 40, 10);
    assert!(
        screen.contains("buran-tui"),
        "the empty-state hint must be visible; got:\n{screen}"
    );
}

#[test]
fn long_transcript_follow_mode_shows_the_last_line() {
    // 50 assistant lines into a 10-row terminal: follow mode must show the
    // TAIL (the newest content), not the head, and never an empty pane.
    let entries = (0..50)
        .map(|i| Entry::Assistant(format!("line {i:02}")))
        .collect();
    let screen = screen_with(entries, 40, 10);
    assert!(
        screen.contains("line 49"),
        "follow mode must show the newest line; got:\n{screen}"
    );
    assert!(
        !screen.contains("line 00"),
        "the oldest line must have scrolled off; got:\n{screen}"
    );
}

/// Regression: follow mode must reach the TRUE bottom of the transcript —
/// including wrapped rows. The transcript used ratatui's own `Wrap` while
/// the scroll offset counted only logical lines; a long streamed reply
/// wraps into more visual rows than were counted, so follow mode stopped
/// short and the tail (`[EndTurn]`, the newest text) sat below the pane,
/// invisible. Fix: hard-wrap before rendering so offset rows == visual
/// rows exactly.
#[test]
fn follow_mode_reaches_the_bottom_of_wrapped_content() {
    // One long assistant reply that wraps far past a 40x8 transcript pane.
    let long_line = "x".repeat(200);
    let mut app = App::default();
    app.entries.push(Entry::Assistant(long_line.clone()));
    app.entries.push(Entry::Assistant("[EndTurn]".into()));

    let mut ratcn: Ratcn<App, buran_tui::ui::Msg> = Ratcn::new();
    let mut terminal = Terminal::new(TestBackend::new(40, 10)).expect("test backend");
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
        .expect("draw");

    let backend = terminal.backend();
    let screen: String = (0..10)
        .map(|y| {
            (0..40)
                .map(|x| {
                    backend
                        .buffer()
                        .cell((x, y))
                        .map(|c| c.symbol())
                        .unwrap_or(" ")
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        screen.contains("[EndTurn]"),
        "follow mode must show the turn-end marker on a wrapped transcript; got:\n{screen}"
    );
}

/// A tool call with an attached diff renders the diff lines under the
/// call line: `-` removals, `+` additions, and the hidden-lines footer
/// when over budget (Claude-Code-style transcript transparency).
#[test]
fn tool_call_diff_renders_minus_plus_and_footer() {
    use buran_tui::diff::diff_lines;

    let old = (0..40).map(|i| format!("line {i}\n")).collect::<String>();
    // Remove 5 lines at the head, append 30 additions: the removals plus
    // header fit the budget, and at least one `+new` line renders before
    // the hidden-count footer.
    let new: String = (5..40).map(|i| format!("line {i}\n")).collect::<String>()
        + &(0..30).map(|i| format!("new{i}\n")).collect::<String>();
    let view = diff_lines("src/app.rs", Some(&old), &new);
    assert!(view.hidden > 0, "test data must overflow the budget");

    let screen = screen_with(
        vec![Entry::ToolCall {
            title: "fs__write".into(),
            status: Some("completed".into()),
            diff: Some(view),
            output: String::new(),
        }],
        80,
        40,
    );

    assert!(
        screen.contains("-line 0"),
        "removed lines visible: {screen}"
    );
    assert!(screen.contains("+new0"), "added lines visible: {screen}");
    assert!(
        screen.contains("more changed lines"),
        "hidden footer visible: {screen}"
    );
    assert!(
        screen.contains("src/app.rs"),
        "path header visible: {screen}"
    );
}

/// A new-file diff (no old_text) renders every line as an addition.
#[test]
fn tool_call_new_file_diff_all_plus() {
    use buran_tui::diff::diff_lines;

    let view = diff_lines("new.rs", None, "fn main() {}\n");
    let screen = screen_with(
        vec![Entry::ToolCall {
            title: "fs__write".into(),
            status: Some("completed".into()),
            diff: Some(view),
            output: String::new(),
        }],
        80,
        20,
    );
    assert!(screen.contains("+fn main()"), "addition visible: {screen}");
    assert!(
        !screen.lines().any(|l| l.contains("-fn")),
        "no removals in a new-file diff: {screen}"
    );
}

/// Streaming tool output: progress deltas append to the last running
/// (open) ToolCall entry and are visible in the transcript while the call
/// runs. The finished update still resolves the entry.
#[test]
fn tool_call_streams_output_into_the_open_entry() {
    let mut app = App::default();
    app.push_tool_call("shell__run_command", None, None);
    app.append_tool_output("$ echo hi\nhi\n");
    assert!(
        app.entries.iter().any(|e| matches!(
            e,
            Entry::ToolCall { output, status: None, .. } if output.contains("hi")
        )),
        "delta must land in the open tool-call entry"
    );

    let entries = std::mem::take(&mut app.entries);
    let screen = screen_with(entries, 80, 20);
    assert!(screen.contains("hi"), "streamed output visible: {screen}");
}

/// Output goes to the OPEN entry: a resolved tool call must not receive
/// further deltas (they would start a fresh open entry).
#[test]
fn tool_call_output_goes_to_the_last_open_entry() {
    let mut app = App::default();
    app.push_tool_call("first", Some("completed".into()), None);
    app.push_tool_call("second", None, None);
    app.append_tool_output("tail");
    let ok = app.entries.iter().any(|e| {
        matches!(
            e,
            Entry::ToolCall { title, output, status: None, .. }
                if title == "second" && output.contains("tail")
        )
    });
    assert!(ok, "delta must attach to the open entry");
}

/// Task 5.5: while streaming, the status row shows a spinner glyph, and two
/// successive frames (the tick advanced) show DIFFERENT glyphs — the
/// spinner is alive, not a frozen character.
#[test]
fn streaming_spinner_glyph_differs_between_frames() {
    let frames: Vec<String> = [0usize, 1]
        .iter()
        .map(|&tick| {
            let mut app = App {
                streaming: true,
                spin_frame: tick,
                ..App::default()
            };
            let mut ratcn: Ratcn<App, buran_tui::ui::Msg> = Ratcn::new();
            let (width, height) = (40u16, 10u16);
            let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("backend");
            terminal
                .draw(|frame| {
                    let _ = buran_tui::ui::draw(
                        frame,
                        frame.area(),
                        &mut app,
                        &mut ratcn,
                        &Theme::default_dark(),
                    );
                })
                .expect("draw");
            // The status row is the last row (above it: border, input).
            (0..width)
                .map(|x| {
                    terminal
                        .backend()
                        .buffer()
                        .cell((x, height - 1))
                        .map(|c| c.symbol().to_string())
                        .unwrap_or_else(|| " ".to_string())
                })
                .collect()
        })
        .collect();
    assert_ne!(frames[0], frames[1], "spinner animated: {frames:?}");
}
/// Regression: the scrollbar's content_length was the row count, but the
/// scroll position tops out at max_offset (row_count - height), so at the
/// true bottom the thumb stopped ~77% down the track — reading as "more
/// content follows". content_length must be the scroll range.
#[test]
fn scrollbar_thumb_reaches_track_bottom_at_follow_mode() {
    let entries: Vec<Entry> = (0..100)
        .map(|i| Entry::Assistant(format!("line {i}")))
        .collect();
    let screen = screen_with(entries, 60, 24);
    // The transcript pane is the top 20 rows (4 bottom rows are chrome).
    let track = (0..20u16)
        .map(|y| {
            screen
                .lines()
                .nth(y as usize)
                .and_then(|l| l.chars().nth(59))
                .unwrap_or(' ')
        })
        .collect::<Vec<_>>();
    assert_eq!(
        track.last(),
        Some(&'\u{2588}'),
        "at follow mode the thumb's last cell must be the track's bottom row; track: {track:?}"
    );
    assert!(
        track.first() == Some(&'\u{2551}') || track.first() == Some(&' '),
        "the thumb must not sit at the top when following the tail; track: {track:?}"
    );
}

/// Overlays are opaque: cells inside the picker box never carry transcript
/// text beneath them, and the slash menu's band hides the rows under it.
#[test]
fn overlays_are_opaque() {
    use buran_tui::ui::Picker;

    let filler = || {
        (0..50)
            .map(|i| Entry::Assistant(format!("filler {i}")))
            .collect::<Vec<Entry>>()
    };

    // Picker open, centered: no "filler" text inside the box's inner area.
    let mut app = App::default();
    for e in filler() {
        app.entries.push(e);
    }
    app.picker = Some(Picker {
        rows: vec![],
        hidden: 0,
        ..Picker::default()
    });
    let screen = screen_with_owned(&mut app, 60, 24);
    let lines: Vec<&str> = screen.lines().collect();
    // Empty picker: box = 3/4 of 60 wide (x 7..51), height 3, centered on
    // 24 rows (y 10..13). Only the box interior must be filler-free — text
    // left of the box and the scrollbar column (59) are legitimately base.
    for y in 10..13u16 {
        let inner: String = lines[y as usize].chars().skip(8).take(43).collect();
        assert!(
            !inner.contains("filler"),
            "picker box must be opaque; row {y}: {inner:?}"
        );
    }

    // Slash menu open: the band (full width, y 16..20 above the bottom
    // chrome) must hide the transcript rows under it.
    let mut app = App::default();
    for e in filler() {
        app.entries.push(e);
    }
    app.commands = vec![buran_tui::ui::CommandRow {
        name: "dump".into(),
        description: "d".into(),
    }];
    app.menu_selected = Some(0);
    app.set_input("/");
    let screen = screen_with_owned(&mut app, 60, 24);
    let lines: Vec<&str> = screen.lines().collect();
    // One filtered row: the band is a single line just above the bottom
    // chrome (y 19).
    for y in 19..20u16 {
        let row = lines[y as usize];
        assert!(
            !row.contains("filler"),
            "menu band must be opaque; row {y}: {row}"
        );
    }
}

fn screen_with_owned(app: &mut App, width: u16, height: u16) -> String {
    let mut ratcn: Ratcn<App, buran_tui::ui::Msg> = Ratcn::new();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test backend");
    terminal
        .draw(|frame| {
            let _ =
                buran_tui::ui::draw(frame, frame.area(), app, &mut ratcn, &Theme::default_dark());
        })
        .expect("draw");
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| {
                    terminal
                        .backend()
                        .buffer()
                        .cell((x, y))
                        .map(|c| c.symbol())
                        .unwrap_or(" ")
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// Picker removal note (2026-12): the `overlays_are_opaque` test below
// once also covered the Ctrl-R session picker overlay; the picker was
// deleted with the single-session loop (ADR 0016 — the multi loop's
// Overview screen owns the session catalog now). The slash-menu opacity
// pin remains.
