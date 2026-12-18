//! Compact unified-diff view of a tool call's file change, rendered
//! Claude-Code-style under the tool-call line: red `-` removed, green `+`
//! added, gray `@@` hunks, collapsed beyond a line budget.
//!
//! The server sends `ToolCallContent::Diff { path, old_text, new_text }`;
//! the *computation* happens once on arrival ([`diff_lines`]), not in the
//! render path.

use similar::TextDiff;

/// A prepared diff, ready to render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffView {
    pub path: String,
    /// Rendered lines: hunk headers and context are `None`-tagged,
    /// removals `Some(false)`, additions `Some(true)`.
    pub lines: Vec<(Option<bool>, String)>,
    /// Counts hidden by the line budget (`… more lines` footer).
    pub hidden: usize,
}

/// Maximum rendered diff lines before collapsing (Claude Code keeps
/// diffs compact; the full file lives in the editor anyway).
const MAX_LINES: usize = 20;
/// Context lines shown around each change hunk.
const CONTEXT: usize = 2;

/// Computes the view from old/new text. `old_text` is `None` for a
/// new file: every line renders as an addition.
pub fn diff_lines(path: &str, old_text: Option<&str>, new_text: &str) -> DiffView {
    let mut lines = vec![(None, path.to_string())];
    let mut hidden = 0usize;

    let empty = String::new();
    let old = old_text.unwrap_or(&empty);
    let diff = TextDiff::from_lines(old, new_text);

    for group in diff.grouped_ops(CONTEXT) {
        for op in group {
            for change in diff.iter_changes(&op) {
                let tag = match change.tag() {
                    similar::ChangeTag::Delete => Some(false),
                    similar::ChangeTag::Insert => Some(true),
                    similar::ChangeTag::Equal => None,
                };
                let raw = change.value().strip_suffix('\n').unwrap_or(change.value());
                let rendered = match tag {
                    Some(false) => format!("-{raw}"),
                    Some(true) => format!("+{raw}"),
                    None => format!("  {raw}"),
                };
                if lines.len() > MAX_LINES {
                    if tag.is_some() {
                        // Only real changes count toward the hidden footer;
                        // context lines are not worth mentioning.
                        hidden += 1;
                    }
                } else {
                    lines.push((tag, rendered.to_string()));
                }
            }
        }
    }
    DiffView {
        path: path.to_string(),
        lines,
        hidden,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modification_shows_minus_and_plus() {
        let view = diff_lines("a.rs", Some("fn a() {\n}\n"), "fn a() -> u8 {\n}\n");
        let text: Vec<&str> = view.lines.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(text[0], "a.rs", "first line is the path header");
        assert!(
            text.iter().any(|l| l.contains("-fn a() {")),
            "-line present: {text:?}"
        );
        assert!(
            text.iter().any(|l| l.contains("+fn a() -> u8 {")),
            "+line present: {text:?}"
        );
        // Context lines are untagged and present.
        assert!(text.iter().any(|l| l.contains("}")), "context: {text:?}");
    }

    #[test]
    fn new_file_all_additions() {
        let view = diff_lines("new.rs", None, "fn main() {}\n");
        assert!(
            view.lines
                .iter()
                .all(|(tag, l)| *tag == Some(true) || l == "new.rs"),
            "everything but the header is an addition: {:?}",
            view.lines
        );
    }

    #[test]
    fn unchanged_files_produce_header_only_via_caller_contract() {
        // The server never sends a diff for unchanged files; the view of
        // identical texts is just the header.
        let view = diff_lines("same.rs", Some("x\n"), "x\n");
        assert_eq!(view.lines.len(), 1);
        assert_eq!(view.lines[0].1, "same.rs");
    }

    #[test]
    fn large_diff_collapses_with_hidden_count() {
        let old = String::new();
        let new: String = (0..50).map(|i| format!("line {i}\n")).collect();
        let view = diff_lines("big.txt", Some(&old), &new);
        assert_eq!(view.lines.len(), MAX_LINES + 1, "header + budget");
        assert!(view.hidden > 0, "overflow counted");
    }

    #[test]
    fn deletion_leaves_only_removals_and_context() {
        let view = diff_lines("d.rs", Some("a\nb\nc\n"), "a\nc\n");
        let text: Vec<&str> = view.lines.iter().map(|(_, l)| l.as_str()).collect();
        assert!(text.iter().any(|l| l.contains("-b")), "{text:?}");
        assert!(
            !text.iter().any(|l| l.starts_with('+') || l.contains("+a")),
            "{text:?}"
        );
    }
}
