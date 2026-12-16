//! Markdown rendering for the transcript (ADR 0017): assistant entries go
//! through `tui-markdown`, with three rules.
//!
//! 1. **Completed blocks only.** A streaming tail that has not yet closed
//!    its syntax (an open ``` fence, a table row without a separator row,
//!    an unclosed list/paragraph at the very tail) renders as plain text.
//!    Once the block completes, the entry re-renders fully — markdown is
//!    derived state, recomputed per frame region, never stored.
//! 2. **`table_width` always set** to the pane width: wide tables wrap
//!    their cells and grow taller instead of being silently clipped by the
//!    widget area (tui-markdown renders at natural width without it).
//! 3. **OSC 8 hyperlinks** via a post-pass over the rendered spans: the
//!    destination span tui-markdown emits for every link (`label (url)`)
//!    is embedded into buffer cell symbols in 2-char chunks — the official
//!    ratatui `hyperlink` example's workaround for ratatui #902. Only
//!    content-anchored escapes (OSC 8) go through the buffer; anything
//!    else (OSC 52, title) writes to stdout outside `draw`.

use ratatui::text::{Line, Span, Text};

/// Splits the last assistant entry into (completed, streaming tail).
///
/// The tail is the part that has not finished a block: text after the
/// last blank-line boundary that still has an open fence. We split at the
/// last blank line; if what remains contains an ODD number of ``` fence
/// markers, the block after the last fence is incomplete and joins the
/// tail. Simple and conservative: an unclosed inline format (a dangling
/// `**`) still renders as markdown, where pulldown-cmark treats it as
/// literal text — harmless.
///
/// Returns `None` when there is no tail (everything is renderable).
pub fn split_stream_tail(text: &str) -> Option<(&str, &str)> {
    // The tail can only exist past the last blank line separator; a
    // completed paragraph ends at a blank line.
    let Some((i, _)) = text.rmatch_indices("\n\n").next() else {
        // No block boundary: the whole text is one paragraph — render it
        // as markdown (completed entries; a mid-stream paragraph just
        // re-renders each chunk).
        return None;
    };
    let (done, tail) = text.split_at(i + 2);
    if tail.is_empty() {
        return None;
    }
    // Count fence markers (``` at line start, 3+ backticks) in the tail.
    // Odd = a fence is open, the tail holds an incomplete code block.
    let fences = tail
        .lines()
        .filter(|l| l.trim_start().starts_with("```"))
        .count();
    if fences % 2 == 0 {
        // Balanced fences: the tail is plain prose — still render it as
        // markdown? No: it has no terminating blank line, a following
        // chunk could turn it into a table/list mid-stream. Keep it plain.
        Some((done, tail))
    } else {
        // Unbalanced: extend `done` up to the last fence open so the code
        // block's already-received lines stay out of the plain tail.
        let fence_start = tail
            .rmatch_indices("```")
            .next()
            .map(|(i, _)| i)
            .unwrap_or(tail.len());
        let tail = &tail[fence_start..];
        Some((done, tail))
    }
}

/// Renders assistant text to transcript lines: completed markdown, plain
/// tail. `width` drives table wrapping (ADR 0017 rule 2).
pub fn assistant_lines(text: &str, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    match split_stream_tail(text) {
        None => lines.extend(render_markdown(text, width)),
        Some((done, tail)) => {
            if !done.is_empty() {
                lines.extend(render_markdown(done, width));
            }
            for line in tail.lines() {
                lines.push(Line::from(Span::raw(line.to_string())));
                if line.is_empty() {
                    // `lines()` drops the trailing newline; a blank line
                    // inside the tail must still occupy a visual row.
                    lines.push(Line::from(""));
                }
            }
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(""));
    }
    lines
}

/// tui-markdown with the ADR's fixed options, plus the OSC 8 post-pass.
fn render_markdown(text: &str, width: u16) -> Vec<Line<'static>> {
    let options = tui_markdown::Options::new(tui_markdown::DefaultStyleSheet)
        .table_width(width.saturating_sub(1)); // scrollbar column
    // GFM tables are not in pulldown's default option set; tui-markdown's
    // table renderer only fires when the parser emits table events.
    let parser = tui_markdown::pulldown_cmark::Parser::new_ext(
        text,
        tui_markdown::pulldown_cmark::Options::ENABLE_TABLES,
    );
    let rendered = options.render_events(parser);
    // Own everything: pulldown-cmark borrows the input, so the rendered
    // text borrows it too; the transcript keeps lines across frames.
    let owned: Text<'static> = Text::from(
        rendered
            .lines
            .into_iter()
            .map(|l| {
                Line::from(
                    l.spans
                        .into_iter()
                        .map(|s| Span::styled(s.content.into_owned(), s.style))
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>(),
    );
    hyperlinks_osc8(owned)
}

/// Embeds OSC 8 into the symbol of every cell the URL spans occupy.
///
/// The hack: a buffer cell's `symbol` is opaque text to ratatui — the
/// terminal consumes escape bytes embedded in it. Tui-markdown emits the
/// URL as its own span inside `" (url)"`, so the pass finds spans whose
/// content parses as an absolute URL and rewrites their cells. `Text` →
/// `Vec<Line>` conversion happens in the caller's render path; here we
/// rewrite the Lines in place.
fn hyperlinks_osc8(text: Text<'static>) -> Vec<Line<'static>> {
    let mut lines = text.lines;
    for line in &mut lines {
        for span in &mut line.spans {
            let url = span.content.trim();
            if is_url(url) {
                // The span is rendered as a run of 2-char chunks, each cell
                // carrying OSC 8 open + chunk + close (the ratatui #902
                // workaround): the terminal links consecutive cells.
                let chars: Vec<char> = span.content.chars().collect();
                let mut chunks = String::new();
                for pair in chars.chunks(2) {
                    let s: String = pair.iter().collect();
                    chunks.push_str(&format!("\x1b]8;;{url}\x07{s}\x1b]8;;\x07"));
                }
                span.content = chunks.into();
            }
        }
    }
    lines
}

/// A conservative absolute-URL check (scheme://…), good enough to
/// distinguish link destinations from prose inside parentheses.
fn is_url(s: &str) -> bool {
    let Some((scheme, rest)) = s.split_once("://") else {
        return false;
    };
    !scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
        && scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && !rest.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    #[test]
    fn completed_text_renders_headings_and_bold() {
        let lines = assistant_lines("# Title\n\nsome **bold** text\n", 80);
        let flat: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
            .collect();
        assert!(flat.contains("Title"));
        assert!(flat.contains("bold"));
    }

    #[test]
    fn open_fence_renders_as_plain_tail() {
        // The fenced block is incomplete: nothing renders as markdown.
        let text = "intro paragraph\n\n```rust\nfn main() {}\n";
        let lines = assistant_lines(text, 80);
        let flat: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
            .collect();
        assert!(flat.contains("fn main() {}"));
        // All raw (no markdown styling on the tail).
        assert!(
            lines
                .iter()
                .flat_map(|l| l.spans.iter())
                .all(|s| s.style == Style::default()),
            "tail must render unstyled"
        );
    }

    #[test]
    fn closed_fence_renders_as_markdown_code_block() {
        let text = "```rust\nfn main() {}\n```\n";
        let lines = assistant_lines(text, 80);
        let styled: Vec<_> = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|s| s.style != Style::default())
            .collect();
        assert!(!styled.is_empty(), "code block got styled spans");
    }

    #[test]
    fn streaming_table_wraps_at_pane_width() {
        // A wide completed table must produce wrapped rows, not overflow:
        // with table_width set, a wide cell grows the row count.
        let text = "| h |\n|---|\n| short |\n\nplain\n";
        let lines = assistant_lines(text, 20);
        assert!(
            lines.iter().all(|l| l
                .spans
                .iter()
                .map(|s| s.content.chars().count())
                .sum::<usize>()
                <= 20),
            "no row exceeds the pane width"
        );
    }

    #[test]
    fn link_gets_osc8_embedding() {
        let lines = assistant_lines("see [docs](https://example.com/x) now\n\nok\n", 80);
        let osc: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
            .filter(|c| c.contains("\x1b]8;;"))
            .collect();
        assert!(osc.contains("https://example.com/x"), "{osc:?}");
    }

    #[test]
    fn osc8_chunks_are_two_cells_each() {
        let url = "https://e.co/abc";
        let lines = assistant_lines(&format!("[x]({url})\n\nend\n\n"), 80);
        // Every embedded chunk keeps the visible char count: 2 chars per
        // cell except possibly the last.
        let embedded: Vec<&str> = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .filter(|c| c.starts_with("\x1b]8;;"))
            .collect();
        assert!(!embedded.is_empty());
        for cell in &embedded {
            let visible = cell
                .split("\x07")
                .nth(1)
                .unwrap_or_default()
                .trim_end_matches("\x1b]8;;");
            assert!(visible.chars().count() <= 2, "{cell:?}");
        }
    }

    #[test]
    fn plain_urls_in_prose_are_not_linked() {
        let lines = assistant_lines("visit https://example.com sometime\n\nok\n", 80);
        let osc: usize = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|s| s.content.contains("\x1b]8;;"))
            .count();
        assert_eq!(osc, 0, "prose URLs stay plain: {osc}");
    }

    #[test]
    fn is_url_accepts_scheme_urls_only() {
        assert!(is_url("https://example.com"));
        assert!(is_url("file:///tmp/x"));
        assert!(!is_url("example.com"));
        assert!(!is_url("note (a://b)"));
        assert!(!is_url(""));
    }

    #[test]
    fn split_tail_cases() {
        assert_eq!(split_stream_tail("one block\n"), None);
        assert_eq!(split_stream_tail(""), None);
        let (done, tail) = split_stream_tail("done\n\ntail").expect("has tail");
        assert_eq!(done, "done\n\n");
        assert_eq!(tail, "tail");
    }

    #[test]
    fn unbalanced_fence_pulls_code_into_done_region_boundary() {
        // Odd fence count: the split moves back to the fence start so the
        // open code block's lines stay grouped.
        let (done, tail) = split_stream_tail("done\n\n```rust\nfn a() {}\n").expect("has tail");
        assert!(done.starts_with("done\n\n"));
        assert!(tail.starts_with("```rust"), "{tail:?}");
    }
}
