//! The editable input line: text buffer + cursor with readline-style
//! editing. Deliberately a plain struct, not a ratatui widget — rendering
//! stays one `Paragraph` in `ui::draw`; this type owns only state and
//! edits, so it is testable without a terminal.

/// The input buffer and its cursor. Invariant: `cursor` is always on a
/// char boundary of `input` — every mutation moves it by whole chars, so
/// slicing `input[..cursor]` is safe.
#[derive(Default)]
pub struct InputLine {
    pub input: String,
    pub cursor: usize,
}

impl InputLine {
    pub fn clear(&mut self) {
        self.input.clear();
        self.cursor = 0;
    }

    /// Inserts a char at the cursor and moves the cursor after it.
    pub fn insert_char(&mut self, ch: char) {
        let at = self.cursor.min(self.input.len());
        self.input.insert(at, ch);
        self.cursor = at + ch.len_utf8();
    }

    /// Deletes the char before the cursor (Backspace semantics); no-op at
    /// the line start.
    pub fn delete_before_cursor(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.input[..self.cursor]
            .chars()
            .next_back()
            .expect("cursor > 0 means a char exists before it");
        let start = self.cursor - prev.len_utf8();
        self.input.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    /// Deletes the word before the cursor (readline `backward-kill-word`):
    /// first any trailing whitespace, then the non-whitespace run. No-op at
    /// the line start.
    pub fn kill_prev_word(&mut self) {
        let before = &self.input[..self.cursor];
        let non_word_end = before.trim_end().len();
        let start = before[..non_word_end]
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
            .map(|(i, ch)| i + ch.len_utf8())
            .unwrap_or(0);
        self.input.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    /// Moves the cursor one char left; no-op at the line start.
    pub fn cursor_left(&mut self) {
        if let Some(prev) = self.input[..self.cursor].chars().next_back() {
            self.cursor -= prev.len_utf8();
        }
    }

    /// Moves the cursor one char right; no-op at the line end.
    pub fn cursor_right(&mut self) {
        if let Some(next) = self.input[self.cursor..].chars().next() {
            self.cursor += next.len_utf8();
        }
    }

    /// Clears the input after submit: buffer and cursor reset together —
    /// a stale cursor past an empty buffer would break the invariant.
    pub fn take_input(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_delete_around_cursor() {
        let mut line = InputLine::default();
        for ch in "hello".chars() {
            line.insert_char(ch);
        }
        assert_eq!(line.input, "hello");
        assert_eq!(line.cursor, 5);
        line.cursor_left();
        line.cursor_left();
        line.delete_before_cursor();
        assert_eq!(line.input, "helo");
        assert_eq!(line.cursor, 2);
        line.insert_char('l');
        assert_eq!(line.input, "hello");
    }

    #[test]
    fn delete_before_cursor_noop_at_start() {
        let mut line = InputLine::default();
        line.insert_char('x');
        line.cursor_left();
        assert_eq!(line.cursor, 0);
        line.delete_before_cursor();
        assert_eq!(line.input, "x");
    }

    #[test]
    fn kill_prev_word_strips_trailing_whitespace_then_word() {
        let mut line = InputLine::default();
        for ch in "one two  ".chars() {
            line.insert_char(ch);
        }
        line.kill_prev_word();
        assert_eq!(line.input, "one ");
        assert_eq!(line.cursor, 4);
        line.kill_prev_word();
        assert_eq!(line.input, "");
        assert_eq!(line.cursor, 0);
    }

    #[test]
    fn kill_prev_word_noop_at_start() {
        let mut line = InputLine::default();
        line.kill_prev_word();
        assert_eq!(line.input, "");
    }

    #[test]
    fn take_input_resets_both_fields() {
        let mut line = InputLine::default();
        for ch in "abc".chars() {
            line.insert_char(ch);
        }
        assert_eq!(line.take_input(), "abc");
        assert_eq!(line.input, "");
        assert_eq!(line.cursor, 0);
    }
}
