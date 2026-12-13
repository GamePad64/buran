//! The ratatui chat view: scrollable transcript, input line, permission
//! modal, status line. Pure rendering plus key-to-action mapping; the
//! event loop in `main.rs` owns terminal setup/teardown and the client.

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratcn::TextArea;
use ratcn::TextAreaState;
use ratcn::Theme;
use ratcn::runtime::{self, ChildId, DeclareCtx, EventResult, FocusState, Ratcn};
use ratcn::text_edit::{CursorMove, WrapMode};

use crate::acp_client::{Answer, PermissionQuestion};

/// Width of the "you: " prompt, which sits left of the field ratcn paints.
const PROMPT_WIDTH: u16 = 5;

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

/// What a key press means to the app loop. Since Task 2 the input line is
/// a ratcn `TextArea`, so editing is the runtime's job and these cover only
/// the app-level outcomes; `None` is spelled [`Msg::Noop`].
#[derive(Debug)]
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

/// Whole UI state: transcript, the multi-line input (a ratcn
/// [`TextAreaState`]), pending permission question, scroll offset (`None`
/// = stick to bottom), turn status, the picker overlay when open, and the
/// command registry + menu state.
#[derive(Default)]
pub struct App {
    pub entries: Vec<Entry>,
    /// The editable input line, owned by ratcn's TextArea component: the
    /// runtime edits it and reports each new state via [`Msg::InputChanged`].
    pub input_state: TextAreaState,
    /// The ratcn-held focus path. Empty/default = the runtime picks the
    /// first focusable component, which is the input line.
    pub focus: FocusState,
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
        let input = self.submitted_text();
        let Some(query) = input.strip_prefix('/') else {
            return Vec::new();
        };
        self.commands
            .iter()
            .filter(|c| c.name.starts_with(query))
            .cloned()
            .collect()
    }

    /// The text to submit: the input's lines, joined the way a turn reads
    /// them (a multi-line input submits as one message with embedded
    /// newlines).
    pub fn submitted_text(&self) -> String {
        self.input_state.value()
    }

    /// Whether a ratcn editor selection is active. The Ctrl+C handler
    /// copies a selection instead of quitting.
    fn has_selection(&self) -> bool {
        self.input_state
            .editor()
            .selection_range()
            .is_some_and(|(from, to)| from != to)
    }

    /// Replaces the input text (session switch drops the draft; a future
    /// compaction or preset would fill it).
    pub fn set_input(&mut self, text: &str) {
        self.input_state = TextAreaState::new(text);
    }

    /// Clears the input.
    pub fn clear_input(&mut self) {
        self.input_state = TextAreaState::default();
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

    /// Maps a key press to an action. Global keys are intercepted first
    /// (the permission modal, the picker, quit, submit, the slash menu);
    /// everything else routes through `ratcn`, which edits the input line
    /// (readline keys: Ctrl+W, Alt+Backspace, Ctrl+K, Home/End, arrows)
    /// and returns the new state as a message this method applies.
    pub fn on_key(&mut self, ratcn: &mut Ratcn<App, Msg>, key: KeyEvent) -> Action {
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

        // Ctrl+C: a selection in the input is a COPY request (ratcn's
        // field routes Ctrl+C itself and copies, without ending the
        // selection) — quit only when the clipboard stays empty.
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if self.has_selection() {
                self.apply_ratcn(ratcn, key);
                return Action::None;
            }
            return Action::Quit;
        }
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Action::Quit;
        }
        // Picker opens only when idle: a switch mid-turn would race the
        // in-flight prompt (and ACP prompt/stop semantics are not worth
        // untangling for v1 of the picker). The status line says so.
        if key.code == KeyCode::Char('r') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return if self.streaming {
                Action::None
            } else {
                Action::OpenPicker
            };
        }

        // Slash menu: '/' opens it (empty query = all commands), Tab
        // completes the selected row into the input, Esc closes. The
        // menu only ever shows rows matching the current `/query`, so
        // Enter falls through to submit — a narrowed menu submits the
        // completed command line as-is.
        if key.code == KeyCode::Char('/')
            && self.menu_selected.is_none()
            && self.submitted_text().is_empty()
            && !self.commands.is_empty()
        {
            self.apply_ratcn(ratcn, key);
            self.menu_selected = Some(0);
            return Action::None;
        }
        if self.menu_selected.is_some() {
            match key.code {
                KeyCode::Char(_) => {
                    self.apply_ratcn(ratcn, key);
                    // Typing narrows the rows; keep the selection in range.
                    let rows = self.menu_rows_filtered().len();
                    if let Some(selected) = self.menu_selected.as_mut() {
                        *selected = (*selected).min(rows.saturating_sub(1));
                    }
                    // A query that matches nothing closes the menu.
                    if rows == 0 {
                        self.menu_selected = None;
                    }
                    return Action::None;
                }
                KeyCode::Tab => {
                    let rows = self.menu_rows_filtered();
                    if let Some(selected) = self.menu_selected
                        && let Some(row) = rows.get(selected)
                    {
                        self.set_input(&format!("/{}", row.name));
                    }
                    self.menu_selected = None;
                    return Action::None;
                }
                KeyCode::Up => {
                    if let Some(selected) = self.menu_selected.as_mut() {
                        *selected = selected.saturating_sub(1);
                    }
                    return Action::None;
                }
                KeyCode::Down => {
                    let rows = self.menu_rows_filtered().len();
                    if let Some(selected) = self.menu_selected.as_mut() {
                        *selected = (*selected + 1).min(rows.saturating_sub(1));
                    }
                    return Action::None;
                }
                KeyCode::Esc => {
                    self.menu_selected = None;
                    return Action::None;
                }
                KeyCode::Backspace => {
                    self.apply_ratcn(ratcn, key);
                    if !self.submitted_text().starts_with('/') {
                        self.menu_selected = None;
                    }
                    return Action::None;
                }
                // Alt+Enter inserts a newline (multi-line input); a newline
                // after '/' can't be a slash command query anymore.
                KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
                    self.apply_ratcn(ratcn, key);
                    self.menu_selected = None;
                    return Action::None;
                }
                _ => {}
            }
        }

        // Plain Enter submits (with the slash menu closed: the menu only
        // ever shows rows matching the `/query`, so the line is already
        // the completed command).
        if key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::ALT) {
            let line = self.submitted_text();
            self.clear_input();
            self.menu_selected = None;
            if line == ":quit" {
                return Action::Quit;
            }
            if line.is_empty() {
                return Action::None;
            }
            self.push_user(&line);
            return Action::Submit(line);
        }

        // Ctrl+Backspace = backward-kill-word. Alt+Backspace and Ctrl+W
        // are editor bindings ratcn consumes; Ctrl+Backspace is not (the
        // editor binds Backspace only without Ctrl), and some terminals
        // translate it to Char('\x08') — both spellings are handled here.
        if (key.code == KeyCode::Backspace && key.modifiers.contains(KeyModifiers::CONTROL))
            || (key.code == KeyCode::Char('\x08') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            self.kill_prev_word();
            return Action::None;
        }

        // Transcript scroll stays app-level: PageUp/PageDown also bound in
        // the editor, but the transcript owns them in buran-tui.
        match (key.modifiers, key.code) {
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
            _ => {
                self.apply_ratcn(ratcn, key);
                Action::None
            }
        }
    }

    /// Routes one key through the ratcn runtime's retained surface and
    /// applies the messages it emits (the new input state, focus moves).
    fn apply_ratcn(&mut self, ratcn: &mut Ratcn<App, Msg>, key: KeyEvent) {
        // A crossterm key converts into the runtime's own vocabulary via
        // `ct::Event` (only the whole crossterm event has a TryFrom for
        // `Event`); a release or an unrepresentable chord routes nowhere.
        let event = runtime::Event::try_from(ratatui::crossterm::event::Event::Key(key));
        let Ok(event) = event else {
            return;
        };
        let result = ratcn.handle_event(event, self);
        if let EventResult::Emit(msg) = result {
            self.update(msg);
        }
    }

    /// Applies one runtime message. The message type is deliberately
    /// narrow (input + focus): the transcript, the picker, and the modal
    /// stay app-owned.
    pub fn update(&mut self, msg: Msg) {
        match msg {
            Msg::InputChanged(state) => self.input_state = state,
            Msg::FocusMoved(focus) => self.focus = focus,
            Msg::Noop => {}
        }
    }

    /// readline `unix-word-rubout` on the ratcn editor, for the
    /// Ctrl+Backspace spellings the editor does not bind.
    fn kill_prev_word(&mut self) {
        let mut editor = self.input_state.editor().clone();
        editor.move_cursor(CursorMove::WordEnd);
        editor.delete_word();
        self.input_state = TextAreaState::from_editor(editor);
    }
}

/// Messages the ratcn component runtime can emit. The input line is a
/// ratcn `TextArea` (Task 2), so each edit arrives as a new
/// [`TextAreaState`]; the picker, the modal, and the transcript stay
/// app-owned and never produce messages.
#[derive(Clone, Debug)]
pub enum Msg {
    /// The input text, cursor, or selection changed; store the state.
    InputChanged(TextAreaState),
    /// Focus moved (Tab, mouse click, runtime auto-resolution). Produced
    /// once a later task binds `Ratcn::focus`; deliberately allowed dead
    /// until then.
    #[allow(dead_code)]
    FocusMoved(FocusState),
    /// Nothing to do (deliberately kept: the placeholder from Task 1).
    #[allow(dead_code)]
    Noop,
}

/// Declares the input field on the bottom row, right of the prompt cells.
/// Public: the integration tests declare the same tree to route keys.
/// Shared by `draw` and the tests' key-routing helper so both describe the
/// same tree — routing needs the declared surface, editing keys are
/// answered against it.
pub fn declare_input_field(ctx: &mut DeclareCtx<'_, App, Msg>) {
    let area = ctx.area();
    let field = Rect {
        x: area.x + PROMPT_WIDTH,
        width: area.width.saturating_sub(PROMPT_WIDTH),
        y: area.bottom().saturating_sub(1),
        height: 1,
    };
    if ctx.state().question.is_none() {
        ctx.component(
            ChildId::Static("input"),
            TextArea::new()
                .value(|app: &App| &app.input_state, Msg::InputChanged)
                .wrap_mode(WrapMode::None),
            field,
        );
    }
}

/// Renders one frame. The ratcn runtime declares the frame first — the
/// input line as a [`TextArea`] bound to [`App::input_state`] — then
/// transcript/status/menu paint as plain ratatui widgets as before.
pub fn draw(frame: &mut Frame, app: &mut App, ratcn: &mut Ratcn<App, Msg>, theme: &Theme) {
    let area = frame.area();
    // The same three-row band as before: the runtime paints the field on
    // the input row (minus the prompt cells), transcript/status/menu stay
    // plain ratatui widgets painted after — with one exception: when the
    // permission modal is up, the field is re-declared disabled so the
    // frozen prompt in `render_input` paints over it unchallenged.
    ratcn.render(frame, area, app, theme, declare_input_field);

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
    // The prompt, then the live text (the field ratcn painted on the same
    // row) — or, while the permission modal owns the keyboard, the text
    // frozen in dim gray: the field is not declared at all that frame, and
    // the draft must not vanish under the user.
    let blocked = app.question.is_some();
    let style = if blocked {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    };
    let mut spans = vec![Span::styled("you: ", Style::default().fg(Color::Cyan))];
    if blocked {
        // The modal owns the keyboard; no edit cursor is shown.
        spans.push(Span::styled(app.submitted_text(), style));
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

    /// Routes one key through the runtime path, the way `main.rs` does:
    /// declare the tree into a scratch buffer (`render_into` — routing
    /// needs a retained surface, and the tests have no terminal), then
    /// `on_key` + `update`.
    fn send_key(app: &mut App, ratcn: &mut Ratcn<App, Msg>, key: KeyEvent) -> Action {
        let area = ratatui::layout::Rect::new(0, 0, 80, 24);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        let theme = Theme::default_dark();
        ratcn.render_into(&mut buffer, area, app, &theme, declare_input_field);
        app.on_key(ratcn, key)
    }

    /// Types `text` one char per key on the runtime path.
    fn type_text(app: &mut App, ratcn: &mut Ratcn<App, Msg>, text: &str) {
        for ch in text.chars() {
            send_key(app, ratcn, key(KeyCode::Char(ch)));
        }
    }

    #[test]
    fn typing_and_submit_on_the_runtime_path() {
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        type_text(&mut app, &mut ratcn, "hi");
        assert_eq!(app.submitted_text(), "hi");
        send_key(&mut app, &mut ratcn, key(KeyCode::Left));
        match send_key(&mut app, &mut ratcn, key(KeyCode::Enter)) {
            Action::Submit(line) => assert_eq!(line, "hi"),
            other => panic!("expected Submit, got {other:?}"),
        }
        assert_eq!(app.submitted_text(), "");
    }

    #[test]
    fn textarea_alt_enter_inserts_newline() {
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        type_text(&mut app, &mut ratcn, "one");
        send_key(
            &mut app,
            &mut ratcn,
            key_with(KeyCode::Enter, KeyModifiers::ALT),
        );
        type_text(&mut app, &mut ratcn, "two");
        assert_eq!(app.submitted_text(), "one\ntwo");

        match send_key(&mut app, &mut ratcn, key(KeyCode::Enter)) {
            Action::Submit(line) => assert_eq!(line, "one\ntwo"),
            other => panic!("expected Submit, got {other:?}"),
        }
        assert_eq!(app.submitted_text(), "");
    }

    #[test]
    fn textarea_ctrl_w_kills_prev_word() {
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        type_text(&mut app, &mut ratcn, "one two  ");
        send_key(
            &mut app,
            &mut ratcn,
            key_with(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.submitted_text(), "one ");
        send_key(
            &mut app,
            &mut ratcn,
            key_with(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.submitted_text(), "");
    }

    #[test]
    fn alt_backspace_kills_prev_word() {
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        type_text(&mut app, &mut ratcn, "one two  ");
        send_key(
            &mut app,
            &mut ratcn,
            key_with(KeyCode::Backspace, KeyModifiers::ALT),
        );
        assert_eq!(app.submitted_text(), "one ");
    }

    #[test]
    fn ctrl_backspace_kills_prev_word() {
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        type_text(&mut app, &mut ratcn, "one two");
        send_key(
            &mut app,
            &mut ratcn,
            key_with(KeyCode::Backspace, KeyModifiers::CONTROL),
        );
        // Ctrl+Backspace is not an editor binding: the app's own arm kills
        // the word through the editor directly.
        assert_eq!(app.submitted_text(), "one ");
    }

    #[test]
    fn home_end_and_arrows_move_cursor() {
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        type_text(&mut app, &mut ratcn, "xyz");
        send_key(&mut app, &mut ratcn, key(KeyCode::Home));
        let (row, col) = app.input_state.cursor();
        assert_eq!(col, 0, "Home jumps to the line start");
        send_key(&mut app, &mut ratcn, key(KeyCode::Char('a')));
        assert_eq!(app.submitted_text(), "axyz");
        send_key(&mut app, &mut ratcn, key(KeyCode::End));
        let (_, col) = app.input_state.cursor();
        assert_eq!(col, 4, "End jumps past the inserted char");
        assert_eq!(row, 0);
    }

    #[test]
    fn left_right_edit_multibyte_text() {
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        type_text(&mut app, &mut ratcn, "абв");
        send_key(&mut app, &mut ratcn, key(KeyCode::Left));
        send_key(&mut app, &mut ratcn, key(KeyCode::Backspace));
        assert_eq!(app.submitted_text(), "ав");
        send_key(&mut app, &mut ratcn, key(KeyCode::Char('ы')));
        assert_eq!(app.submitted_text(), "аыв");
    }

    #[test]
    fn empty_enter_submits_nothing() {
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        assert!(matches!(
            send_key(&mut app, &mut ratcn, key(KeyCode::Enter)),
            Action::None
        ));
    }

    #[test]
    fn colon_quit_submits_quit() {
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        type_text(&mut app, &mut ratcn, ":quit");
        assert!(matches!(
            send_key(&mut app, &mut ratcn, key(KeyCode::Enter)),
            Action::Quit
        ));
    }

    /// Review focus: Ctrl+C copies a selection (ratcn's field routes the
    /// chord itself) and must NOT quit; without a selection it quits.
    #[test]
    fn ctrl_c_quits_only_without_clipboard() {
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        type_text(&mut app, &mut ratcn, "hello");
        // Select everything: Home, then Shift+End.
        send_key(&mut app, &mut ratcn, key(KeyCode::Home));
        send_key(
            &mut app,
            &mut ratcn,
            key_with(KeyCode::End, KeyModifiers::SHIFT),
        );
        assert!(
            app.input_state
                .editor()
                .selection_range()
                .is_some_and(|(from, to)| from != to),
            "Shift+End selected the text"
        );
        assert!(
            matches!(
                send_key(
                    &mut app,
                    &mut ratcn,
                    key_with(KeyCode::Char('c'), KeyModifiers::CONTROL)
                ),
                Action::None
            ),
            "a selection turns Ctrl+C into copy, not quit"
        );
        assert_eq!(app.submitted_text(), "hello", "copy must not delete");
        assert!(
            ratcn.take_clipboard().is_some(),
            "the copy landed in the runtime clipboard"
        );

        // No selection: quit.
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        assert!(matches!(
            send_key(
                &mut app,
                &mut ratcn,
                key_with(KeyCode::Char('c'), KeyModifiers::CONTROL)
            ),
            Action::Quit
        ));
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
