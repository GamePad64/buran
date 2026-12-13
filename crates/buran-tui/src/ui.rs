//! The ratatui chat view: scrollable transcript, input line, permission
//! modal, status line. Pure rendering plus key-to-action mapping; the
//! event loop in `main.rs` owns terminal setup/teardown and the client.

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratcn::Theme;
use ratcn::runtime::Ratcn;

use crate::acp_client::{Answer, PermissionQuestion};

/// How the transcript is split into entries.
pub enum Entry {
    /// One user input line, echoed verbatim.
    User(String),
    /// Assistant text, possibly many chunks concatenated into one entry.
    Assistant(String),
    /// A permission decision the user made on a tool call.
    Permission { title: String, outcome: String },
    /// A tool call the agent made (transparency for allow_all: no modal
    /// asks, so the transcript is the only place the calls are visible).
    /// `diff` renders Claude-Code-style under the call line when the
    /// call changed a file (agent's `ToolCallContent::Diff`).
    ToolCall {
        title: String,
        status: Option<String>,
        diff: Option<crate::diff::DiffView>,
    },
}

/// What a key press means to the app loop.
pub enum Action {
    /// Append the typed line to the transcript and send it.
    Submit(String),
    /// Quit the app.
    Quit,
    /// Open the session picker (Ctrl-R).
    OpenPicker,
    /// User picked a session in the picker; the loop switches.
    SwitchSession(String),
    /// Nothing (consumed by the view: typing, scrolling, modal answers).
    None,
}

/// The session picker overlay. Opened with Ctrl-R when no turn is in
/// flight and no permission modal is up; `rows`/`hidden` come from
/// [`crate::sessions::catalog`].
#[derive(Default)]
pub struct Picker {
    pub rows: Vec<crate::sessions::SessionRow>,
    pub hidden: usize,
    pub selected: usize,
}

impl Picker {
    /// Moves the selection, wrapping circularly like the slash menu: Up on
    /// the first row jumps to the last and back.
    pub fn move_selection(&mut self, delta: i32) {
        let len = self.rows.len();
        if len == 0 {
            return;
        }
        self.selected = (self.selected as i32 + delta).rem_euclid(len as i32) as usize;
    }
}

/// One row of the slash-completion menu: the protocol's AvailableCommand
/// is flattened here so the view never reaches into the SDK types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRow {
    pub name: String,
    pub description: String,
}

/// Whole UI state: transcript, input buffer + cursor, pending permission
/// question, scroll offset (`None` = stick to bottom), turn status, the
/// picker overlay when open, and the command registry + menu state.
#[derive(Default)]
pub struct App {
    pub entries: Vec<Entry>,
    /// The editable input line (buffer + cursor + edit operations).
    pub line: crate::input_line::InputLine,
    /// `Some` while the agent awaits a permission answer.
    pub question: Option<PermissionQuestion>,
    /// Manual scroll offset from the bottom; `None` follows the tail.
    pub scroll: Option<u16>,
    pub streaming: bool,
    pub picker: Option<Picker>,
    /// Slash commands from the agent's announcement (empty until one
    /// arrives: an old agent = no menu, '/' just types).
    pub commands: Vec<CommandRow>,
    /// Menu selection while open; `None` = closed.
    pub menu_selected: Option<usize>,
}

impl App {
    /// Rows filtered by the current `/query` prefix — the render path
    /// and the navigation bound. Empty while the menu is closed or the
    /// input is not a `/query`.
    pub fn menu_rows_filtered(&self) -> Vec<CommandRow> {
        if self.menu_selected.is_none() {
            return Vec::new();
        }
        let Some(query) = self.line.input.strip_prefix('/') else {
            return Vec::new();
        };
        self.commands
            .iter()
            .filter(|c| c.name.starts_with(query))
            .cloned()
            .collect()
    }

    /// Whether turn cancellation is available: a turn is streaming AND
    /// nothing else owns Esc (the permission modal answers the question,
    /// the picker and the slash menu close themselves on Esc).
    pub fn can_cancel(&self) -> bool {
        self.streaming
            && self.question.is_none()
            && self.picker.is_none()
            && self.menu_selected.is_none()
    }
}

impl App {
    /// Appends assistant text: joins onto the trailing assistant entry so
    /// streamed chunks read as one message.
    pub fn append_assistant(&mut self, chunk: &str) {
        match self.entries.last_mut() {
            Some(Entry::Assistant(text)) => text.push_str(chunk),
            _ => self.entries.push(Entry::Assistant(chunk.to_string())),
        }
        self.scroll = None;
    }

    /// Adds/updates a tool-call entry: a fresh entry on start, status
    /// appended to the LAST matching entry on completion. `diff` attaches
    /// to that same entry (file-changing calls render the diff beneath).
    pub fn push_tool_call(
        &mut self,
        title: &str,
        status: Option<String>,
        diff: Option<crate::diff::DiffView>,
    ) {
        match status {
            None => {
                self.entries.push(Entry::ToolCall {
                    title: title.to_string(),
                    status: None,
                    diff: None,
                });
            }
            Some(status) => {
                // Find the last matching open entry (matching by title is
                // enough for v1: parallel same-name calls render as one).
                for entry in self.entries.iter_mut().rev() {
                    if let Entry::ToolCall {
                        title: t,
                        status: s,
                        diff: d,
                    } = entry
                        && t == title
                        && s.is_none()
                    {
                        *s = Some(status);
                        *d = diff;
                        self.scroll = None;
                        return;
                    }
                }
                // No open entry (out-of-order update): append as resolved.
                self.entries.push(Entry::ToolCall {
                    title: title.to_string(),
                    status: Some(status),
                    diff,
                });
            }
        }
        self.scroll = None;
    }

    pub fn push_user(&mut self, line: &str) {
        self.entries.push(Entry::User(line.to_string()));
        self.scroll = None;
    }

    fn push_permission(&mut self, question: &PermissionQuestion, outcome: &str) {
        self.entries.push(Entry::Permission {
            title: question.title().to_string(),
            outcome: outcome.to_string(),
        });
        self.scroll = None;
    }

    /// Maps a key press to an action. While the permission modal is up it
    /// captures y/n/Esc; otherwise input keys edit the buffer.
    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        if let Some(question) = self.question.as_mut() {
            let outcome = match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    question.answer(Answer::Allow);
                    "allowed"
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    question.answer(Answer::Reject);
                    "rejected"
                }
                KeyCode::Esc => {
                    question.answer(Answer::Cancel);
                    "cancelled"
                }
                _ => return Action::None,
            };
            let question = self.question.take().expect("checked Some above");
            self.push_permission(&question, outcome);
            return Action::None;
        }

        // The picker captures the keyboard while open: navigation and
        // confirm/cancel are its keys; everything else is dropped so a
        // stray character cannot leak into the input buffer of a session
        // the user is about to leave.
        if let Some(picker) = self.picker.as_mut() {
            return match key.code {
                KeyCode::Up => {
                    picker.move_selection(-1);
                    Action::None
                }
                KeyCode::Down => {
                    picker.move_selection(1);
                    Action::None
                }
                KeyCode::Enter => {
                    let picker = self.picker.take().expect("checked Some above");
                    match picker.rows.into_iter().nth(picker.selected) {
                        Some(row) => Action::SwitchSession(row.id),
                        None => Action::None,
                    }
                }
                KeyCode::Esc => {
                    self.picker = None;
                    Action::None
                }
                _ => Action::None,
            };
        }

        match (key.modifiers, key.code) {
            (m, KeyCode::Char('c')) if m.contains(KeyModifiers::CONTROL) => Action::Quit,
            (m, KeyCode::Char('q')) if m.contains(KeyModifiers::CONTROL) => Action::Quit,
            // Picker opens only when idle: a switch mid-turn would race the
            // in-flight prompt (and ACP prompt/stop semantics are not worth
            // untangling for v1 of the picker). The status line says so.
            (m, KeyCode::Char('r')) if m.contains(KeyModifiers::CONTROL) => {
                if self.streaming {
                    return Action::None;
                }
                Action::OpenPicker
            }
            // Slash menu: '/' opens it (empty query = all commands), Tab
            // completes the selected row into the input, Esc closes. The
            // menu only ever shows rows matching the current `/query`, so
            // Enter falls through to submit — a narrowed menu submits the
            // completed command line as-is.
            (_, KeyCode::Char('/'))
                if self.menu_selected.is_none()
                    && self.line.input.is_empty()
                    && !self.commands.is_empty() =>
            {
                self.line.insert_char('/');
                self.menu_selected = Some(0);
                Action::None
            }
            (_, KeyCode::Char(ch)) if self.menu_selected.is_some() => {
                self.line.insert_char(ch);
                // Typing narrows the rows; keep the selection in range.
                let rows = self.menu_rows_filtered().len();
                if let Some(selected) = self.menu_selected.as_mut() {
                    *selected = (*selected).min(rows.saturating_sub(1));
                }
                // A query that matches nothing closes the menu.
                if rows == 0 {
                    self.menu_selected = None;
                }
                Action::None
            }
            (_, KeyCode::Tab) if self.menu_selected.is_some() => {
                let rows = self.menu_rows_filtered();
                if let Some(selected) = self.menu_selected
                    && let Some(row) = rows.get(selected)
                {
                    self.line.input = format!("/{}", row.name);
                    self.line.cursor = self.line.input.len();
                }
                self.menu_selected = None;
                Action::None
            }
            (_, KeyCode::Up) if self.menu_selected.is_some() => {
                if let Some(selected) = self.menu_selected.as_mut() {
                    *selected = selected.saturating_sub(1);
                }
                Action::None
            }
            (_, KeyCode::Down) if self.menu_selected.is_some() => {
                let rows = self.menu_rows_filtered().len();
                if let Some(selected) = self.menu_selected.as_mut() {
                    *selected = (*selected + 1).min(rows.saturating_sub(1));
                }
                Action::None
            }
            (_, KeyCode::Esc) if self.menu_selected.is_some() => {
                self.menu_selected = None;
                Action::None
            }
            (_, KeyCode::Backspace) if self.menu_selected.is_some() => {
                self.line.delete_before_cursor();
                if !self.line.input.starts_with('/') {
                    self.menu_selected = None;
                }
                Action::None
            }
            // Alt+Enter inserts a newline (multi-line input); plain Enter
            // below submits. Must sit above the submit arm.
            (m, KeyCode::Enter) if m.contains(KeyModifiers::ALT) => {
                self.line.insert_char('\n');
                // A newline after '/' can't be a slash command query anymore.
                if self.menu_selected.is_some() {
                    self.menu_selected = None;
                }
                Action::None
            }
            (_, KeyCode::Enter) => {
                let line = self.line.take_input();
                self.menu_selected = None;
                if line == ":quit" {
                    return Action::Quit;
                }
                if line.is_empty() {
                    return Action::None;
                }
                self.push_user(&line);
                Action::Submit(line)
            }
            // Ctrl+W = readline `unix-word-rubout`; same word deletion as
            // Ctrl/Alt+Backspace below.
            (KeyModifiers::CONTROL, KeyCode::Char('w')) => {
                self.line.kill_prev_word();
                Action::None
            }
            // Ctrl+Backspace / Alt+Backspace = backward-kill-word. Some
            // terminals deliver the modifiers on Backspace, others translate
            // Ctrl+Backspace to Char('\x08') (and Alt+Backspace to Esc +
            // that byte), so both encodings are matched. Must sit above the
            // plain-Backspace arm, which otherwise matches every Backspace.
            (m, KeyCode::Backspace)
                if m.contains(KeyModifiers::CONTROL) || m.contains(KeyModifiers::ALT) =>
            {
                self.line.kill_prev_word();
                Action::None
            }
            (KeyModifiers::CONTROL, KeyCode::Char('\x08')) => {
                self.line.kill_prev_word();
                Action::None
            }
            (_, KeyCode::Backspace) => {
                self.line.delete_before_cursor();
                Action::None
            }
            // Arrow keys move the edit cursor within the input line; the
            // slash menu navigates with Up/Down only, so Left/Right stay
            // free for text editing even while the menu is open.
            (_, KeyCode::Left) => {
                self.line.cursor_left();
                Action::None
            }
            (_, KeyCode::Right) => {
                self.line.cursor_right();
                Action::None
            }
            // Home/End jump to the line boundaries (readline parity:
            // without them a multi-line typo fix means holding an arrow).
            (_, KeyCode::Home) => {
                self.line.cursor = 0;
                Action::None
            }
            (_, KeyCode::End) => {
                self.line.cursor = self.line.input.len();
                Action::None
            }
            // PageUp/PageDown scroll the transcript away from the tail;
            // newly appended content resets to follow mode.
            (m, KeyCode::PageUp) if m.is_empty() => {
                self.scroll = Some(self.scroll.unwrap_or(0).saturating_add(5));
                Action::None
            }
            (m, KeyCode::PageDown) if m.is_empty() => match self.scroll {
                Some(0) | None => {
                    self.scroll = None;
                    Action::None
                }
                Some(n) => {
                    self.scroll = Some(n.saturating_sub(5));
                    Action::None
                }
            },
            (_, KeyCode::Char(ch)) => {
                self.line.insert_char(ch);
                Action::None
            }
            _ => Action::None,
        }
    }
}

/// Messages the ratcn component runtime can emit. Components are declared
/// in later tasks; only the placeholder exists at this stage, so `Noop`
/// has no producer yet (until then it is deliberately allowed dead).
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub enum Msg {
    Noop,
}

/// Renders one frame. The ratcn runtime declares the frame first (no
/// components yet — they arrive in later tasks); transcript/status/input
/// then paint as plain ratatui widgets as before, so visuals are
/// unchanged at this stage.
pub fn draw(frame: &mut Frame, app: &mut App, ratcn: &mut Ratcn<App, Msg>, theme: &Theme) {
    let area = frame.area();
    ratcn.render(frame, area, app, theme, |_ctx| {
        // Components are declared in later tasks; nothing yet.
    });

    // When the slash menu is open, reserve one line per filtered row (the
    // registry can hold many commands — a fixed 2-row band silently hid
    // rows 3+). Otherwise the three-row layout is unchanged.
    let menu_height = if app.menu_selected.is_some() {
        app.menu_rows_filtered().len() as u16 + 1
    } else {
        0
    };
    let [transcript, status, menu, input] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(menu_height),
        Constraint::Length(1),
    ])
    .areas(area);

    render_transcript(frame, app, transcript);
    render_status(frame, app, status);
    if menu_height > 0 {
        render_menu(frame, app, menu);
    }
    render_input(frame, app, input);
    if let Some(picker) = &app.picker {
        render_picker(frame, picker, area);
    }
    if let Some(question) = &app.question {
        render_modal(frame, question, area);
    }
}

fn render_transcript(frame: &mut Frame, app: &App, area: Rect) {
    let logical = transcript_lines(app);
    // Hard-wrap BEFORE rendering: the scroll offset counts VISUAL rows, and
    // the widget's own word-wrap would produce more rows than we count —
    // follow mode would stop short of the true bottom and the newest line
    // (the `[EndTurn]` marker, streamed tail) would sit below the pane,
    // invisible. Pre-wrapping here makes the row count exact, so offset
    // `visual_count - height` always lands on the real end. The Paragraph
    // therefore renders without `Wrap` — content is already wrapped.
    let lines = wrap_lines(logical, area.width);
    // Follow mode (no manual scroll): offset = visual_rows - height, so the
    // last row sits at the pane bottom. NOT `u16::MAX` — ratatui 0.30 walks
    // `next_line()` per offset row and early-returns once past the content,
    // so an oversized offset renders an EMPTY pane (an earlier regression).
    // Clamping to the real count keeps follow mode correct for any size.
    let row_count = lines.len().min(u16::MAX as usize) as u16;
    let offset = app.scroll.unwrap_or(row_count.saturating_sub(area.height));
    let paragraph = Paragraph::new(lines).scroll((offset, 0));
    frame.render_widget(paragraph, area);
}

/// Hard-wraps logical lines into visual rows of at most `width` cells
/// (char-count based, no word breaking): splitting is deterministic, so
/// the row count the scroll offset uses is the row count rendered. Wide
/// (CJK) glyphs count as one cell here — the wrap point can then exceed
/// the pane by a cell on such lines, an accepted approximation (the
/// alternative is unicode-width, another dependency for one call site).
fn wrap_lines(lines: Vec<Line<'static>>, width: u16) -> Vec<Line<'static>> {
    if width == 0 {
        return lines;
    }
    let width = width as usize;
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;

    // Closes the row under construction. `current` is taken even when
    // empty: an empty logical line must still occupy one visual row, or
    // paragraph spacing collapses and the offset drifts again.
    fn flush(out: &mut Vec<Line<'static>>, current: &mut Vec<Span<'static>>, used: &mut usize) {
        out.push(Line::from(std::mem::take(current)));
        *used = 0;
    }

    for line in lines {
        for span in line.spans {
            let style = span.style;
            for ch in span.content.chars() {
                if used == width {
                    flush(&mut out, &mut current, &mut used);
                }
                match current.last_mut() {
                    // Adjacent runs of the same style merge back into one
                    // span, keeping the row list small on long paragraphs.
                    // `Cow::to_mut` materializes the borrowed string once;
                    // further pushes then hit the owned buffer.
                    Some(last) if last.style == style => {
                        last.content.to_mut().push(ch);
                    }
                    _ => current.push(Span::styled(ch.to_string(), style)),
                }
                used += 1;
            }
        }
        flush(&mut out, &mut current, &mut used);
    }
    out
}

fn transcript_lines(app: &App) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for entry in &app.entries {
        match entry {
            Entry::User(text) => lines.push(Line::from(Span::styled(
                format!("you > {text}"),
                Style::default().fg(Color::Cyan),
            ))),
            Entry::Assistant(text) => {
                for line in text.lines() {
                    lines.push(Line::from(Span::raw(line.to_string())));
                }
            }
            Entry::ToolCall {
                title,
                status,
                diff,
            } => {
                let suffix = match status {
                    Some(s) => format!(" [{s}]"),
                    None => " [running]".to_string(),
                };
                lines.push(Line::from(Span::styled(
                    format!("tool > {title}{suffix}"),
                    Style::default().fg(Color::DarkGray),
                )));
                if let Some(view) = diff {
                    for (tag, text) in &view.lines {
                        let style = match tag {
                            Some(true) => Style::default().fg(Color::Green),
                            Some(false) => Style::default().fg(Color::Red),
                            None => Style::default().fg(Color::DarkGray),
                        };
                        lines.push(Line::from(Span::styled(text.clone(), style)));
                    }
                    if view.hidden > 0 {
                        lines.push(Line::from(Span::styled(
                            format!("  … {} more changed lines", view.hidden),
                            Style::default().fg(Color::DarkGray),
                        )));
                    }
                }
            }
            Entry::Permission { title, outcome } => {
                let color = match outcome.as_str() {
                    "allowed" => Color::Green,
                    _ => Color::Red,
                };
                lines.push(Line::from(Span::styled(
                    format!("tool > {title} [{outcome}]"),
                    Style::default().fg(color),
                )));
            }
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "buran-tui — type a message, Enter to send; :quit or Ctrl+C exits",
            Style::default().fg(Color::DarkGray),
        )));
    }
    lines
}

fn render_status(frame: &mut Frame, app: &App, area: Rect) {
    let state = if app.question.is_some() {
        Span::styled(
            " permission? ",
            Style::default().bg(Color::Yellow).fg(Color::Black),
        )
    } else if app.streaming {
        Span::styled(
            " streaming… (Esc: cancel the turn; Ctrl-R waits) ",
            Style::default().bg(Color::Blue).fg(Color::White),
        )
    } else {
        Span::styled(
            " ready (Ctrl-R: sessions) ",
            Style::default().fg(Color::DarkGray),
        )
    };
    frame.render_widget(Line::from(vec![state]), area);
}

fn render_input(frame: &mut Frame, app: &App, area: Rect) {
    let blocked = app.question.is_some();
    let style = if blocked {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    };
    let mut spans = vec![Span::styled("you: ", Style::default().fg(Color::Cyan))];
    if blocked {
        // The modal owns the keyboard; no edit cursor is shown.
        spans.push(Span::styled(String::new(), style));
    } else {
        // The cursor is drawn at its true position: reversed highlight on
        // the char under it, or a caret block past the end of the line.
        let cursor = app.line.cursor.min(app.line.input.len());
        spans.push(Span::styled(app.line.input[..cursor].to_string(), style));
        match app.line.input[cursor..].chars().next() {
            Some(ch) => {
                spans.push(Span::styled(
                    ch.to_string(),
                    style.add_modifier(Modifier::REVERSED),
                ));
                spans.push(Span::styled(
                    app.line.input[cursor + ch.len_utf8()..].to_string(),
                    style,
                ));
            }
            None => {
                spans.push(Span::styled("▏", Style::default().fg(Color::Cyan)));
            }
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_picker(frame: &mut Frame, picker: &Picker, area: Rect) {
    // 3/4 width, up to 12 rows + footer + 2 border lines, centered.
    let width = (area.width * 3 / 4).max(40).min(area.width);
    let list_height = picker.rows.len().min(12) as u16;
    let height = (list_height + 3).min(area.height);
    let box_area = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" sessions — Ctrl-R, Enter opens, Esc closes ")
        .border_style(Style::default().fg(Color::Cyan));

    // The picker renders a ratatui `List` so scrolling (the 12-row window
    // over longer catalogs) and the selection highlight are the widget's
    // job, not ours; the footer (hidden count) sits below the list inside
    // the same bordered box.
    let inner = block.inner(box_area);
    let list_area = if picker.hidden > 0 {
        Rect {
            height: inner.height.saturating_sub(1),
            ..inner
        }
    } else {
        inner
    };
    let items: Vec<ListItem> = picker
        .rows
        .iter()
        .map(|row| {
            let age = crate::sessions::relative_age(row.started_at, jiff::Timestamp::now());
            // cwd shortened to its last component: the picker is filtered to
            // one directory anyway, and the full path eats the title.
            let dir = row
                .cwd
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| row.cwd.display().to_string());
            let title = row.title.clone().unwrap_or_else(|| "(empty)".into());
            ListItem::new(format!("{age:>4}  {dir}  {title}"))
        })
        .collect();
    let empty = items.is_empty();
    let mut state = ListState::default();
    if !picker.rows.is_empty() {
        state.select(Some(picker.selected.min(picker.rows.len() - 1)));
    }
    let list = List::new(items)
        .highlight_symbol(" > ")
        .style(if empty {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default()
        })
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_stateful_widget(list, list_area, &mut state);
    if empty {
        frame.render_widget(Paragraph::new("no sessions in this directory"), list_area);
    }
    if picker.hidden > 0 {
        let footer = Rect {
            y: inner.y + inner.height.saturating_sub(1),
            height: 1.min(inner.height),
            ..inner
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!(
                    "  {} more in other directories (resume there to see them)",
                    picker.hidden
                ),
                Style::default().fg(Color::DarkGray),
            )),
            footer,
        );
    }
}

/// The slash-completion menu: one row per filtered command (name +
/// description), the selected one highlighted. Drawn in the reserved band
/// between status and input — an inline strip, not an overlay, so the
/// transcript never hides behind it.
fn render_menu(frame: &mut Frame, app: &App, area: Rect) {
    let rows = app.menu_rows_filtered();
    let items: Vec<ListItem> = rows
        .iter()
        .map(|row| ListItem::new(format!("/{}  {}", row.name, row.description)))
        .collect();
    let mut state = ListState::default();
    if !rows.is_empty() {
        state.select(Some(app.menu_selected.unwrap_or(0).min(rows.len() - 1)));
    }
    let list = List::new(items)
        .highlight_symbol(" > ")
        .style(Style::default().fg(Color::DarkGray))
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_stateful_widget(list, area, &mut state);
}

fn render_modal(frame: &mut Frame, question: &PermissionQuestion, area: Rect) {
    // 60% width, centered, at most 7 lines tall.
    let width = (area.width * 3 / 5).max(30).min(area.width);
    let height = 7.min(area.height);
    let box_area = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" permission required ")
        .border_style(Style::default().fg(Color::Yellow));
    let body = format!(
        "{}\n\n[y] allow   [n] reject   [Esc] cancel",
        question.title()
    );
    frame.render_widget(Paragraph::new(body).block(block), box_area);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn key_with(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn left_right_move_cursor_within_input() {
        let mut app = App::default();
        for ch in "abc".chars() {
            app.on_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(app.line.input, "abc");
        assert_eq!(app.line.cursor, 3);

        app.on_key(key(KeyCode::Left));
        app.on_key(key(KeyCode::Left));
        assert_eq!(app.line.cursor, 1);

        app.on_key(key(KeyCode::Char('X')));
        assert_eq!(app.line.input, "aXbc");
        assert_eq!(app.line.cursor, 2);

        // Clamped at both ends: no panic, no wraparound.
        app.on_key(key(KeyCode::Left));
        app.on_key(key(KeyCode::Left));
        app.on_key(key(KeyCode::Left));
        assert_eq!(app.line.cursor, 0);
        app.on_key(key(KeyCode::Right));
        app.on_key(key(KeyCode::Right));
        app.on_key(key(KeyCode::Right));
        app.on_key(key(KeyCode::Right));
        assert_eq!(app.line.cursor, app.line.input.len());
    }

    #[test]
    fn backspace_deletes_before_cursor() {
        let mut app = App::default();
        for ch in "ab".chars() {
            app.on_key(key(KeyCode::Char(ch)));
        }
        app.on_key(key(KeyCode::Left));
        app.on_key(key(KeyCode::Backspace));
        assert_eq!(app.line.input, "b");
        assert_eq!(app.line.cursor, 0);
        // At the start of the line Backspace is a no-op.
        app.on_key(key(KeyCode::Backspace));
        assert_eq!(app.line.input, "b");
        assert_eq!(app.line.cursor, 0);
    }

    #[test]
    fn cursor_is_multibyte_safe() {
        let mut app = App::default();
        for ch in "абв".chars() {
            app.on_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(app.line.cursor, 6); // 3 chars × 2 bytes
        app.on_key(key(KeyCode::Left));
        assert_eq!(app.line.cursor, 4);
        app.on_key(key(KeyCode::Backspace));
        assert_eq!(app.line.input, "ав");
        assert_eq!(app.line.cursor, 2);
        app.on_key(key(KeyCode::Char('ы')));
        assert_eq!(app.line.input, "аыв");
        assert_eq!(app.line.cursor, 4);
    }

    #[test]
    fn submit_resets_cursor_with_buffer() {
        let mut app = App::default();
        for ch in "hi".chars() {
            app.on_key(key(KeyCode::Char(ch)));
        }
        app.on_key(key(KeyCode::Left));
        match app.on_key(key(KeyCode::Enter)) {
            Action::Submit(line) => assert_eq!(line, "hi"),
            _ => panic!("expected Submit"),
        }
        assert_eq!(app.line.input, "");
        assert_eq!(app.line.cursor, 0);
    }

    #[test]
    fn alt_enter_inserts_newline_plain_enter_submits() {
        let mut app = App::default();
        for ch in "one".chars() {
            app.on_key(key(KeyCode::Char(ch)));
        }
        app.on_key(key_with(KeyCode::Enter, KeyModifiers::ALT));
        for ch in "two".chars() {
            app.on_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(app.line.input, "one\ntwo");
        assert_eq!(app.line.cursor, "one\ntwo".len());

        match app.on_key(key(KeyCode::Enter)) {
            Action::Submit(line) => assert_eq!(line, "one\ntwo"),
            _ => panic!("expected Submit"),
        }
        assert_eq!(app.line.input, "");
        assert_eq!(app.line.cursor, 0);
    }

    #[test]
    fn ctrl_w_kills_prev_word() {
        let mut app = App::default();
        for ch in "one two  ".chars() {
            app.on_key(key(KeyCode::Char(ch)));
        }
        app.on_key(key_with(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.line.input, "one ");
        app.on_key(key_with(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.line.input, "");
        assert_eq!(app.line.cursor, 0);
    }

    #[test]
    fn ctrl_alt_backspace_kill_prev_word() {
        let mut app = App::default();
        for ch in "one two  ".chars() {
            app.on_key(key(KeyCode::Char(ch)));
        }
        app.on_key(key_with(KeyCode::Backspace, KeyModifiers::CONTROL));
        assert_eq!(app.line.input, "one ");
        app.on_key(key_with(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(app.line.input, "");
        // Cursor did not move past the (now shorter) buffer.
        assert_eq!(app.line.cursor, 0);

        // Some terminals encode Ctrl+Backspace as Char('\x08').
        for ch in "ab cd".chars() {
            app.on_key(key(KeyCode::Char(ch)));
        }
        app.on_key(key_with(KeyCode::Char('\x08'), KeyModifiers::CONTROL));
        assert_eq!(app.line.input, "ab ");
    }

    #[test]
    fn kill_prev_word_at_start_is_noop() {
        let mut app = App::default();
        app.on_key(key_with(KeyCode::Backspace, KeyModifiers::CONTROL));
        assert_eq!(app.line.input, "");
        assert_eq!(app.line.cursor, 0);
    }

    #[test]
    fn home_end_jump_to_boundaries() {
        let mut app = App::default();
        for ch in "xyz".chars() {
            app.on_key(key(KeyCode::Char(ch)));
        }
        app.on_key(key(KeyCode::Home));
        assert_eq!(app.line.cursor, 0);
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(app.line.input, "axyz");
        app.on_key(key(KeyCode::End));
        assert_eq!(app.line.cursor, app.line.input.len());
    }

    #[test]
    fn wrap_lines_respects_width_and_preserves_styles() {
        let logical = vec![Line::from(Span::styled(
            "abcdefghij",
            Style::default().fg(Color::Cyan),
        ))];
        let rows = wrap_lines(logical, 4);
        assert_eq!(rows.len(), 3, "10 cells into width 4 wraps to 3 rows");
        let text: String = rows
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert_eq!(text, "abcdefghij");
        // Style survives the split: every fragment keeps the color.
        assert!(
            rows.iter()
                .all(|l| l.spans.iter().all(|s| s.style.fg == Some(Color::Cyan)))
        );
    }

    #[test]
    fn wrap_lines_keeps_empty_lines_as_rows() {
        let logical = vec![Line::from("first"), Line::from(""), Line::from("third")];
        let rows = wrap_lines(logical, 10);
        assert_eq!(rows.len(), 3, "an empty logical line is one visual row");
    }

    #[test]
    fn cancel_available_only_while_streaming_without_modal() {
        let mut app = App::default();
        assert!(!app.can_cancel());
        app.streaming = true;
        assert!(app.can_cancel());
        // The permission question owns Esc; cancel must not fire through it.
        let (tx, _rx) = tokio::sync::oneshot::channel();
        app.question = Some(PermissionQuestion::new("tool".into(), Vec::new(), tx));
        assert!(!app.can_cancel());
        // The picker and the slash menu also consume Esc.
        app.question = None;
        app.picker = Some(Picker::default());
        assert!(!app.can_cancel());
        app.picker = None;
        app.menu_selected = Some(0);
        assert!(!app.can_cancel());
    }
}
