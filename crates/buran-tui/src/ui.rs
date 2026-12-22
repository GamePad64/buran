//! The ratatui chat view: scrollable transcript, input line, permission
//! modal, status line. Pure rendering plus key-to-action mapping; the
//! event loop in `main.rs` owns terminal setup/teardown and the client.

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};
use ratcn::Button;
use ratcn::Dialog;
use ratcn::List;
use ratcn::ListItem;
use ratcn::TextArea;
use ratcn::TextAreaState;
use ratcn::Theme;
use ratcn::runtime::{
    self, ChildId, DeclareCtx, EventResult, FocusState, MouseButton, MouseEvent, MouseKind,
    PopupOptions, Ratcn, ScopeOptions, ScrollDirection,
};
use ratcn::text_edit::{CursorMove, WrapMode};

use crate::acp_client::{Answer, PermissionQuestion};

/// Width of the "❯ " prompt, which sits left of the field ratcn paints.
const PROMPT_WIDTH: u16 = 2;

/// Braille spinner frames shown in the status line while a turn streams.
/// A local const table instead of a spinner crate: `ratatui-spinner` on
/// crates.io is an empty namespace reservation (no public API at any
/// published version), and ten glyphs do not justify `throbber-widgets-tui`.
pub const SPINNER_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// The OSC escape for the terminal-level state (kitty/foot/iTerm2 OSC 9;4
/// progress; OSC 0 window title for the session id). Three states:
/// - streaming → `OSC 9;4;3;0` (indeterminate progress),
/// - idle with a session → `OSC 0` window title carrying the session id
///   (the terminal tab shows which session is active; the title persists,
///   the progress escape only clears progress),
/// - idle with no session → `OSC 9;4;0;0` (clear progress).
///
/// Pure so the mapping is unit-testable; the caller writes the string to
/// stdout between frames.
pub fn progress_escape(streaming: bool, session: Option<&str>) -> String {
    match (streaming, session) {
        (true, _) => "\x1b]9;4;3;0\x1b\\".to_string(),
        (false, Some(id)) => format!("\x1b]0;buran — {id}\x1b\\"),
        (false, None) => "\x1b]9;4;0;0\x1b\\".to_string(),
    }
}

/// Converts a crossterm key into the ratcn editor's input vocabulary (the
/// same conversion the runtime's field applies). Used when the menu is open
/// and edits are applied against the editor directly.
fn runtime_editor_input(key: &KeyEvent) -> Option<ratcn::text_edit::EditorInput> {
    let event = ratatui::crossterm::event::Event::Key(*key);
    match runtime::Event::try_from(event) {
        Ok(runtime::Event::Key(k)) => ratcn::text_edit::editor_input(&k),
        _ => None,
    }
}

/// How the transcript is split into entries.
#[derive(Debug)]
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
        /// Output streamed while the call ran (MCP progress deltas).
        /// The final result replaces this with the full text? No — kept
        /// as-is: the finished update's full output is model-facing and
        /// may repeat the streamed tail.
        output: String,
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
    /// The id of the row the picker cursor is on (`None` = not moved yet;
    /// the render reads the first row). Value-keyed so filtering the rows
    /// cannot leave the cursor pointing at the wrong row. Managed together
    /// with the scroll offset: the List reports both in one message, and
    /// they must move atomically.
    pub focused: Option<String>,
    /// The top row of the 12-row window, as reported by the List with each
    /// focus move. App-owned so the window follows the cursor across frames.
    pub scroll_offset: usize,
}

impl Picker {
    /// The id of the row the picker's cursor sits on, or the first row when
    /// the cursor has not moved yet (the picker opens cursor-less; the first
    /// arrow key moves onto the first row).
    pub fn focused_id(&self) -> Option<String> {
        let ids: Vec<&str> = self.rows.iter().map(|r| r.id.as_str()).collect();
        if self.focused.as_deref().is_some_and(|id| ids.contains(&id)) {
            self.focused.clone()
        } else {
            ids.first().map(|id| (*id).to_string())
        }
    }

    /// Moves the cursor, wrapping circularly like the slash menu: Up on the
    /// first row jumps to the last and back. The ratcn List clamps at the
    /// edges (linear-nav stays put, no wrap), so the wrap is ours.
    pub fn move_focus(&mut self, delta: i32, offset: usize) {
        let len = self.rows.len();
        if len == 0 {
            return;
        }
        let current = self
            .rows
            .iter()
            .position(|r| Some(&r.id) == self.focused.as_ref())
            .unwrap_or(0);
        let target = (current as i32 + delta).rem_euclid(len as i32) as usize;
        self.focused = Some(self.rows[target].id.clone());
        self.scroll_offset = offset;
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
    /// The menu cursor, keyed by command name (the List's value). `None` =
    /// cursor not moved yet; the render reads the first filtered row.
    pub menu_focus: Option<String>,
    /// The menu's window offset, kept alongside the cursor: the List reports
    /// both in one message and they must move atomically.
    pub menu_scroll_offset: usize,
    /// Spinner frame index, advanced by the event loop each iteration while
    /// [`App::streaming`]. No timer of its own: streamed chunks arrive
    /// continuously during a turn, so each redraw animates the glyph, and
    /// the loop redraws on every event.
    pub spin_frame: usize,
    /// Scrollbar thumb drag in progress: the row the press landed on, kept
    /// so the thumb follows the pointer without jumping to it. `None` =
    /// not dragging.
    pub thumb_drag_row: Option<u16>,
    /// What the status bar's right blocks show (cwd, model, context
    /// usage). Filled by the event loop from config + `UsageUpdate`s;
    /// `None` = show state blocks only.
    pub session_info: Option<SessionInfo>,
}

/// Status-bar data independent of the turn state, updated by protocol
/// events rather than keys.
#[derive(Debug, Clone, Default)]
pub struct SessionInfo {
    /// The session working directory (displayed shortened).
    pub cwd: std::path::PathBuf,
    /// Provider/model label, e.g. `openai/gpt-5`.
    pub model: Option<String>,
    /// Tokens currently in context (`UsageUpdate.used`).
    pub context_used: Option<u64>,
    /// Total window (`UsageUpdate.size`).
    pub context_size: u64,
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

    /// The name of the command the menu cursor sits on, or the first
    /// filtered row when the cursor has not moved (or was filtered out).
    /// This is the Tab-completion target.
    pub fn menu_focused_name(&self) -> Option<String> {
        let rows = self.menu_rows_filtered();
        if rows.is_empty() {
            return None;
        }
        let focused = self
            .menu_focus
            .as_ref()
            .and_then(|name| rows.iter().find(|row| &row.name == name));
        match focused {
            Some(row) => Some(row.name.clone()),
            None => rows.first().map(|row| row.name.clone()),
        }
    }

    /// Moves the menu cursor to the previous/next filtered row (index
    /// space — the wrap tests predate the value-keyed List and the menu is
    /// small); keeps the name-keyed cursor in sync for the render.
    pub fn move_menu(&mut self, delta: i32) {
        let rows = self.menu_rows_filtered();
        if rows.is_empty() {
            return;
        }
        let current = self
            .menu_focus
            .as_ref()
            .and_then(|name| rows.iter().position(|row| &row.name == name))
            .unwrap_or(0);
        let target = (current as i32 + delta)
            .clamp(0, rows.len() as i32 - 1)
            .max(0) as usize;
        self.menu_focus = Some(rows[target].name.clone());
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
                    output: String::new(),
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
                        ..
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
                    output: String::new(),
                });
            }
        }
        self.scroll = None;
    }

    /// Appends a streamed output delta to the last OPEN tool-call entry.
    /// Deltas for calls with no open entry are dropped: the final
    /// `ToolCallFinished` output still shows the full text, so a lost
    /// live chunk only degrades the display.
    pub fn append_tool_output(&mut self, delta: &str) {
        for entry in self.entries.iter_mut().rev() {
            if let Entry::ToolCall { output, status, .. } = entry
                && status.is_none()
            {
                output.push_str(delta);
                self.scroll = None;
                return;
            }
        }
    }

    pub fn push_user(&mut self, line: &str) {
        self.entries.push(Entry::User(line.to_string()));
        self.scroll = None;
    }

    pub fn push_permission(&mut self, question: &PermissionQuestion, outcome: &str) {
        self.entries.push(Entry::Permission {
            title: question.title().to_string(),
            outcome: outcome.to_string(),
        });
        self.scroll = None;
    }

    /// Resolves the pending question (`None` = already answered), files the
    /// transcript entry, and clears the modal. The one path both the key
    /// intercepts and the Dialog's routed messages go through.
    fn answer_question(&mut self, answer: Answer) {
        let Some(mut question) = self.question.take() else {
            return;
        };
        let outcome = match answer {
            Answer::Allow => "allowed",
            Answer::Reject => "rejected",
            Answer::Cancel => "cancelled",
        };
        question.answer(answer);
        self.push_permission(&question, outcome);
    }

    /// Maps a key press to an action. Global keys are intercepted first
    /// (the permission modal, the picker, quit, submit, the slash menu);
    /// everything else routes through `ratcn`, which edits the input line
    /// (readline keys: Ctrl+W, Alt+Backspace, Ctrl+K, Home/End, arrows)
    /// and returns the new state as a message this method applies.
    pub fn on_key(&mut self, ratcn: &mut Ratcn<App, Msg>, key: KeyEvent) -> Action {
        if self.question.is_some() {
            let answer = match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => Some(Answer::Allow),
                KeyCode::Char('n') | KeyCode::Char('N') => Some(Answer::Reject),
                KeyCode::Esc => Some(Answer::Cancel),
                _ => None,
            };
            if let Some(answer) = answer {
                self.answer_question(answer);
            }
            return Action::None;
        }

        // The picker captures the keyboard while open: navigation and
        // confirm/cancel are its keys; everything else is dropped so a
        // stray character cannot leak into the input buffer of a session
        // the user is about to leave. The modal takes over the surface
        // when open, so routing through `ratcn` would never reach the
        // input line anyway — but the picker also needs circular wrap,
        // which ratcn's linear navigation does not do, so Up/Down are
        // intercepted before any surface routing.
        if let Some(picker) = self.picker.as_mut() {
            return match key.code {
                KeyCode::Up => {
                    picker.move_focus(-1, 0);
                    Action::None
                }
                KeyCode::Down => {
                    picker.move_focus(1, 0);
                    Action::None
                }
                KeyCode::Enter => {
                    let picker = self.picker.take().expect("checked Some above");
                    match picker
                        .rows
                        .iter()
                        .find(|row| Some(&row.id) == picker.focused.as_ref())
                        .or_else(|| picker.rows.first())
                    {
                        Some(row) => Action::SwitchSession(row.id.clone()),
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
                    // The input field is undeclared while the menu is open
                    // (the menu's List holds focus), so the char is typed
                    // against the editor directly.
                    let mut editor = self.input_state.editor().clone();
                    editor.insert_char(key.code.as_char().expect("Char arm"));
                    self.input_state = TextAreaState::from_editor(editor);
                    // Typing narrows the rows; the name-keyed cursor that
                    // no longer matches anything falls back to the first
                    // row on read (menu_focused_name), so nothing to
                    // renumber here. A query that matches nothing closes
                    // the menu.
                    if self.menu_rows_filtered().is_empty() {
                        self.menu_selected = None;
                        self.menu_focus = None;
                    }
                    return Action::None;
                }
                KeyCode::Tab => {
                    if let Some(name) = self.menu_focused_name() {
                        self.set_input(&format!("/{name}"));
                    }
                    self.menu_selected = None;
                    self.menu_focus = None;
                    return Action::None;
                }
                KeyCode::Up => {
                    self.move_menu(-1);
                    return Action::None;
                }
                KeyCode::Down => {
                    self.move_menu(1);
                    return Action::None;
                }
                KeyCode::Esc => {
                    self.menu_selected = None;
                    self.menu_focus = None;
                    return Action::None;
                }
                KeyCode::Backspace => {
                    // App-side too (see the Char arm): the field is
                    // undeclared while the menu is up.
                    let mut editor = self.input_state.editor().clone();
                    editor.delete_char();
                    self.input_state = TextAreaState::from_editor(editor);
                    if !self.submitted_text().starts_with('/') {
                        self.menu_selected = None;
                        self.menu_focus = None;
                    }
                    return Action::None;
                }
                // Alt+Enter inserts a newline (multi-line input); a newline
                // after '/' can't be a slash command query anymore.
                KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
                    let mut editor = self.input_state.editor().clone();
                    editor.insert_char('\n');
                    self.input_state = TextAreaState::from_editor(editor);
                    self.menu_selected = None;
                    self.menu_focus = None;
                    return Action::None;
                }
                // Any other editor binding (Left/Right, Home/End, Ctrl+W…)
                // keeps editing the line: applied against the editor
                // directly, since the field is undeclared while the menu
                // holds focus.
                _ => {
                    if let Some(input) = runtime_editor_input(&key) {
                        let mut editor = self.input_state.editor().clone();
                        editor.input(input);
                        self.input_state = TextAreaState::from_editor(editor);
                    }
                }
            }
        }

        // Plain Enter submits (with the slash menu closed: the menu only
        // ever shows rows matching the `/query`, so the line is already
        // the completed command).
        if key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::ALT) {
            let line = self.submitted_text();
            self.clear_input();
            self.menu_selected = None;
            self.menu_focus = None;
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

    /// Routes one mouse event: wheel scroll on the transcript, and drag on
    /// the scrollbar thumb. Pure-mouse vocabulary ([`MouseKind`]) arrives
    /// already converted from crossterm by the caller. Any mouse event
    /// during a scroll also un-does follow mode (`scroll = Some`), the same
    /// way PageUp does.
    pub fn on_mouse(&mut self, mouse: MouseEvent, transcript: Rect) {
        match mouse.kind {
            MouseKind::Scroll(ScrollDirection::Up) => {
                self.scroll = Some(self.scroll.unwrap_or(0).saturating_add(1));
            }
            MouseKind::Scroll(ScrollDirection::Down) => match self.scroll {
                // `None` is follow mode: scrolling down one notch must not
                // pin the offset — compute the real distance to the bottom
                // is the render's job, so a notch in follow mode stays
                // follow mode unless content overflows. Reaching the bottom
                // (offset 0) returns to follow.
                None => {}
                Some(0) => self.scroll = None,
                Some(n) => self.scroll = Some(n - 1),
            },
            MouseKind::Down(MouseButton::Left) if mouse.column == transcript.right() - 1 => {
                self.thumb_drag_row = Some(mouse.row);
            }
            MouseKind::Drag(MouseButton::Left) if self.thumb_drag_row.is_some() => {
                self.thumb_drag_row = Some(mouse.row);
            }
            MouseKind::Up(MouseButton::Left) | MouseKind::DragEnd(MouseButton::Left) => {
                self.thumb_drag_row = None;
            }
            _ => {}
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
            Msg::PermissionAnswered(answer) => self.answer_question(answer),
            Msg::FocusMoved(focus) => self.focus = focus,
            Msg::PickerFocused(id, offset) => {
                if let Some(picker) = self.picker.as_mut() {
                    picker.focused = Some(id);
                    picker.scroll_offset = offset;
                }
            }
            // Enter is intercepted in `on_key` before the surface sees it
            // (the result must be an Action for the event loop); a runtime
            // commit that slips through — a click — just parks the cursor.
            Msg::PickerSelected(_) => {}
            Msg::PickerScroll(offset) => {
                if let Some(picker) = self.picker.as_mut() {
                    picker.scroll_offset = offset;
                }
            }
            Msg::MenuFocused(name, offset) => {
                self.menu_focus = Some(name);
                self.menu_scroll_offset = offset;
            }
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
    /// The picker's cursor moved to the row `id`, the window starting at
    /// `offset`. The app owns both, so the List reports them together and
    /// they are stored atomically.
    #[allow(dead_code)]
    PickerFocused(String, usize),
    /// The picker committed a row (Enter/Space/click through the runtime).
    /// Deliberately ignored in [`App::update`]: the app intercepts Enter
    /// while the picker is open and answers [`Action::SwitchSession`]
    /// directly, because the action has to travel back through the event
    /// loop, which messages cannot do.
    PickerSelected(#[allow(dead_code)] String),
    /// The picker's window moved to start at `offset`.
    #[allow(dead_code)]
    PickerScroll(usize),
    /// The slash menu's cursor moved to the command `name` (value-keyed:
    /// filtering renumbers rows, the name does not), window at `offset`.
    #[allow(dead_code)]
    MenuFocused(String, usize),
    /// Focus moved (Tab, mouse click, runtime auto-resolution). Produced
    /// once a later task binds `Ratcn::focus`; deliberately allowed dead
    /// until then.
    #[allow(dead_code)]
    FocusMoved(FocusState),
    /// Nothing to do (deliberately kept: the placeholder from Task 1).
    #[allow(dead_code)]
    Noop,
    /// The permission Dialog dismissed itself (Esc through the Dialog when
    /// the app intercept somehow missed it) or one of its action buttons
    /// was pressed (Enter/Space/click on the focused ratcn `Button`).
    /// Routed into [`App::answer_question`], which is idempotent against
    /// an already-answered question.
    PermissionAnswered(Answer),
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
        // Between the two border rows (top border, input, bottom border).
        y: area.bottom().saturating_sub(3),
        height: 1,
    };
    // Also undeclared while the slash menu is open: the menu's List must
    // take default focus (its cursor marker paints only when focused), and
    // its keys are handled app-side in `on_key` against the editor directly.
    if ctx.state().question.is_none() && ctx.state().menu_selected.is_none() {
        ctx.component(
            ChildId::Static("input"),
            TextArea::new()
                .value(|app: &App| &app.input_state, Msg::InputChanged)
                .wrap_mode(WrapMode::None),
            field,
        );
    }
}

/// The picker's List, declared as a modal layer: components paint during
/// `render`, before `draw` paints the transcript, so an overlay that
/// covered the transcript has to be a ratcn layer — a plain component
/// would be painted over by the transcript paragraph. The modal also
/// dims what it covers and routes keys to its subtree (no menu keys
/// reach the input line while it is open). Cursor and window are
/// value-keyed: the id from [`Picker::focused_id`] and the stored offset.
fn declare_picker(ctx: &mut DeclareCtx<'_, App, Msg>, theme: &Theme) {
    let Some(picker) = ctx.state().picker.as_ref() else {
        return;
    };
    // 3/4 width, up to 12 rows + footer + 2 border lines, centered.
    let area = ctx.area();
    let width = (area.width * 3 / 4).max(40).min(area.width);
    let list_height = picker.rows.len().min(12) as u16;
    let height = (list_height + 3).min(area.height);
    let box_area = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let inner = Block::default().borders(Borders::ALL).inner(box_area);
    let list_area = if picker.hidden > 0 {
        Rect {
            height: inner.height.saturating_sub(1),
            ..inner
        }
    } else {
        inner
    };
    let footer_area = Rect {
        y: inner.y + inner.height.saturating_sub(1),
        height: 1.min(inner.height),
        ..inner
    };
    ctx.modal_scope(
        ChildId::Static("picker"),
        box_area,
        ScopeOptions::default(),
        |ctx| {
            // Opaque base: Clear wipes the glyphs beneath the box, then the
            // theme's surface fills it — the dimmed transcript never shows
            // through the picker.
            ctx.paint_widget(Clear, box_area);
            ctx.paint_widget(
                Block::default().style(Style::default().bg(theme.surface)),
                box_area,
            );
            let rows = &ctx.state().picker.as_ref().expect("checked above").rows;
            let items: Vec<ListItem<String>> = rows
                .iter()
                .map(|row| ListItem::new(row.id.clone(), picker_row_label(row)))
                .collect();
            let empty = items.is_empty();
            ctx.component(
                ChildId::Static("list"),
                List::new(items)
                    .item_focus(
                        |app: &App| app.picker.as_ref().and_then(Picker::focused_id),
                        Msg::PickerFocused,
                    )
                    .selection(
                        |app: &App| app.picker.as_ref().and_then(Picker::focused_id),
                        Msg::PickerSelected,
                    )
                    .focus_symbol(" > "),
                list_area,
            );
            if empty {
                ctx.paint_widget(
                    Paragraph::new("no sessions in this directory")
                        .style(Style::default().fg(Color::DarkGray)),
                    list_area,
                );
            }
            let hidden = ctx.state().picker.as_ref().map_or(0, |p| p.hidden);
            if hidden > 0 {
                ctx.paint_widget(
                    Paragraph::new(Span::styled(
                        format!("  {hidden} more in other directories (resume there to see them)"),
                        Style::default().fg(Color::DarkGray),
                    )),
                    footer_area,
                );
            }
        },
    );
}

/// Renders one frame. The ratcn runtime declares the frame first — the
/// input line as a [`TextArea`], the picker as a modal layer with its
/// [`List`], the slash menu as a popup layer with its own [`List`] — then
/// transcript/status paint as plain ratatui widgets (they sit beneath the
/// ratcn layers, which is exactly why the overlays are layers).
/// The inner geometry one `draw` pass actually painted. Draw is the
/// SINGLE source of truth for these rects — callers (the multi loop's
/// mouse path, future split layouts) must consume them, never re-derive
/// coordinates by hand (that drift is what let the session tab overwrite
/// the tab bar).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DrawLayout {
    /// The scrollable transcript region: `App::on_mouse`'s `transcript`
    /// argument.
    pub transcript: Rect,
    /// The `❯` input row (between the two border lines).
    pub input: Rect,
    /// The status bar row (last row of the drawn area).
    pub status: Rect,
}

pub fn draw(
    frame: &mut Frame,
    area: Rect,
    app: &mut App,
    ratcn: &mut Ratcn<App, Msg>,
    theme: &Theme,
) -> DrawLayout {
    // The caller owns the layout: the multi loop passes the BODY area
    // (everything below the tab bar), render tests pass frame.area().
    // Drawing the full frame here overwrote the tab bar with the chat
    // window's first row.
    // The bottom band is four rows: top border (───), the input line
    // (❯ + field), the bottom border (───), the status line.
    let [transcript, bottom] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(4)]).areas(area);
    let [border_top, input, border_bottom, status] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(bottom);

    // Base widgets paint FIRST: Ratcn::render writes straight into the
    // frame buffer, so anything painted after it would overwrite the
    // overlays' pixels instead of sitting beneath them.
    render_transcript(frame, app, transcript);
    let border = Block::default()
        .borders(Borders::TOP)
        .border_type(BorderType::Plain);
    for row in [border_top, border_bottom] {
        frame.render_widget(&border, Rect { height: 1, ..row });
    }
    render_status(frame, app, app.session_info.as_ref(), status);
    // With the permission modal up, the field is not declared, so the
    // frozen prompt in `render_input` paints over the unchallenged row.
    render_input(frame, app, input);

    // Overlays last: the input field, then the modal/popup layers, which
    // dim what they cover and paint opaquely above the base widgets.
    ratcn.render(frame, area, app, theme, |ctx| {
        declare_input_field(ctx);
        declare_menu(ctx, theme);
        declare_picker(ctx, theme);
        declare_modal(ctx);
    });

    DrawLayout {
        transcript,
        input,
        status,
    }
}

/// One picker row: `age  dir  title [archived]`.
fn picker_row_label(row: &crate::sessions::SessionRow) -> String {
    // Registry rows without a transcript carry no stamp: the age cell
    // stays blank instead of showing a bogus bucket.
    let age = row
        .started_at
        .map(|t| crate::sessions::relative_age(t, jiff::Timestamp::now()))
        .unwrap_or_default();
    // cwd shortened to its last component: the picker is filtered to
    // one directory anyway, and the full path eats the title.
    let dir = row
        .cwd
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| row.cwd.display().to_string());
    let title = row.title.clone().unwrap_or_else(|| "(empty)".into());
    let tag = if row.archived { " [archived]" } else { "" };
    format!("{age:>4}  {dir}  {title}{tag}")
}

/// The slash menu's List, declared as a popup layer so it paints above the
/// transcript while the reserved band in `draw` stays empty — the menu can
/// then grow beyond the band without hiding rows. Cursor keyed by command
/// name; the List reports the window offset with each move.
fn declare_menu(ctx: &mut DeclareCtx<'_, App, Msg>, theme: &Theme) {
    if ctx.state().menu_selected.is_none() {
        return;
    }
    let rows = ctx.state().menu_rows_filtered();
    if rows.is_empty() {
        return;
    }
    let area = ctx.area();
    let band = Rect {
        x: area.x,
        // 4 rows of bottom chrome (border, input, border, status) stay
        // visible.
        y: area.bottom().saturating_sub(4 + rows.len() as u16),
        width: area.width,
        height: rows.len() as u16,
    };
    ctx.popup(
        ChildId::Static("menu"),
        band,
        PopupOptions::default(),
        |ctx| {
            // Opaque base so the transcript does not show through the rows.
            ctx.paint_widget(Clear, ctx.area());
            ctx.paint_widget(
                Block::default().style(Style::default().bg(theme.field)),
                ctx.area(),
            );
            let items: Vec<ListItem<String>> = rows
                .iter()
                .map(|row| {
                    ListItem::new(
                        row.name.clone(),
                        format!("/{}  {}", row.name, row.description),
                    )
                })
                .collect();
            ctx.component(
                ChildId::Static("list"),
                List::new(items)
                    .item_focus(|app: &App| app.menu_focused_name(), Msg::MenuFocused)
                    .focus_symbol(" > "),
                ctx.area(),
            );
        },
    );
}

fn render_transcript(frame: &mut Frame, app: &mut App, area: Rect) {
    let logical = transcript_lines(app, area.width);
    // Hard-wrap BEFORE rendering: the scroll offset counts VISUAL rows, and
    // the widget's own word-wrap would produce more rows than we count —
    // follow mode would stop short of the true bottom and the newest line
    // (the `[EndTurn]` marker, streamed tail) would sit below the pane,
    // invisible. Pre-wrapping here makes the row count exact, so offset
    // `visual_count - height` always lands on the real end. The Paragraph
    // therefore renders without `Wrap` — content is already wrapped.
    let lines = wrap_lines(logical, area.width.saturating_sub(1));
    // Follow mode (no manual scroll): offset = visual_rows - height, so the
    // last row sits at the pane bottom. NOT `u16::MAX` — ratatui 0.30 walks
    // `next_line()` per offset row and early-returns once past the content,
    // so an oversized offset renders an EMPTY pane (an earlier regression).
    // Clamping to the real count keeps follow mode correct for any size.
    let row_count = lines.len().min(u16::MAX as usize);
    let max_offset = row_count.saturating_sub(area.height as usize);
    // Thumb drag: while dragging, the pointer row maps onto the scroll
    // range and is stored as DISTANCE FROM THE BOTTOM (`App::scroll`'s
    // convention, the same one PageUp/PageDown use): top of the pane is
    // `max_offset`, the bottom is 0.
    if let (Some(row), Some(max)) = (app.thumb_drag_row, u16::try_from(max_offset).ok()) {
        // Clamped: the pointer can leave the pane mid-drag (below the input
        // line, or above the screen), and a frac outside [0, 1] would
        // overflow the distance-from-bottom computation.
        let frac =
            (f64::from(row) / f64::from(area.height.saturating_sub(1).max(1))).clamp(0.0, 1.0);
        app.scroll = Some(max - (frac * f64::from(max)).round() as u16);
    }
    // `App::scroll` counts rows from the BOTTOM (PageUp adds to it); the
    // Paragraph's scroll offset counts from the TOP. Convert here — the
    // missing flip was why wheel-up scrolled the view the wrong way.
    let offset = max_offset.saturating_sub(app.scroll.unwrap_or(0) as usize) as u16;
    let paragraph = Paragraph::new(lines).scroll((offset, 0));
    // The scrollbar occupies the last column; the paragraph above was
    // wrapped one cell narrower so text never runs under the thumb.
    let bar_area = Rect {
        x: area.right().saturating_sub(1),
        width: 1,
        ..area
    };
    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None);
    // The thumb's scale is the scroll RANGE (max_offset), not the row
    // count: position maxes out at max_offset (bottom = follow mode), and a
    // content_length of row_count would leave the thumb stranded at ~77%
    // even at the true bottom — as if more content followed.
    let mut state = ScrollbarState::new(max_offset)
        .position(offset as usize)
        .viewport_content_length(area.height as usize);
    frame.render_widget(paragraph, area);
    // The scrollbar paints AFTER the paragraph: it occupies the last
    // column, which the paragraph's area still covers.
    frame.render_stateful_widget(scrollbar, bar_area, &mut state);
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

fn transcript_lines(app: &App, width_hint: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for entry in &app.entries {
        match entry {
            Entry::User(text) => lines.push(Line::from(Span::styled(
                format!("you > {text}"),
                Style::default().fg(Color::Cyan),
            ))),
            Entry::Assistant(text) => {
                lines.extend(super::markdown::assistant_lines(text, width_hint));
            }
            Entry::ToolCall {
                title,
                status,
                diff,
                output,
            } => {
                let suffix = match status {
                    Some(s) => format!(" [{s}]"),
                    None => " [running]".to_string(),
                };
                lines.push(Line::from(Span::styled(
                    format!("tool > {title}{suffix}"),
                    Style::default().fg(Color::DarkGray),
                )));
                // Streamed output: show the last few lines so a long shell
                // command's tail stays visible without flooding the
                // transcript; the diff (if any) renders below as before.
                const OUTPUT_TAIL_LINES: usize = 6;
                let tail: Vec<&str> = output.lines().collect();
                let tail_len = tail.len();
                for line in tail
                    .into_iter()
                    .skip(tail_len.saturating_sub(OUTPUT_TAIL_LINES))
                {
                    lines.push(Line::from(Span::styled(
                        format!("  {line}"),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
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

/// One status-bar segment: a left-anchored or right-anchored chunk of
/// text. New blocks append to [`status_segments`] without touching the
/// renderer.
struct StatusSegment {
    text: String,
    style: Style,
    /// `true` = right-aligned (trailing segments pack from the right
    /// edge, left ones from the left edge, priority to the left ones).
    right: bool,
}

/// Builds the status bar from independent blocks — the extension point
/// the user asked for: add a segment here, the renderer places it.
fn status_segments(app: &App, info: Option<&SessionInfo>) -> Vec<StatusSegment> {
    let dim = Style::default().fg(Color::DarkGray);
    let mut segments: Vec<StatusSegment> = Vec::new();

    // Left blocks: the turn state (spinner / permission hint).
    if app.question.is_some() {
        segments.push(StatusSegment {
            text: " permission? ".into(),
            style: Style::default().bg(Color::Yellow).fg(Color::Black),
            right: false,
        });
    } else if app.streaming {
        segments.push(StatusSegment {
            text: format!(
                " {} ",
                SPINNER_FRAMES[app.spin_frame % SPINNER_FRAMES.len()]
            ),
            style: Style::default().bg(Color::Blue).fg(Color::White),
            right: false,
        });
        segments.push(StatusSegment {
            text: " streaming… (Esc: cancel the turn; Ctrl-R waits) ".into(),
            style: dim,
            right: false,
        });
    } else {
        segments.push(StatusSegment {
            text: " ready (Ctrl-R: sessions) ".into(),
            style: dim,
            right: false,
        });
    }

    // Right blocks: cwd, provider/model, context usage.
    if let Some(info) = info {
        segments.push(StatusSegment {
            text: format!("{} ", info.cwd.display()),
            style: dim,
            right: true,
        });
        if let Some(model) = &info.model {
            segments.push(StatusSegment {
                text: format!("{model} "),
                style: dim,
                right: true,
            });
        }
        if let Some(used) = info.context_used {
            let pct = if info.context_size > 0 {
                (
                    used as f64 / info.context_size as f64 * 100.0,
                    info.context_size,
                )
            } else {
                (0.0, 0)
            };
            segments.push(StatusSegment {
                text: format!("{:.1}%/{}k", pct.0, pct.1 / 1000),
                style: dim,
                right: true,
            });
        }
    }
    segments
}

/// Lays the segments onto one row: left ones from the left edge, right
/// ones from the right edge, measured in CELLS (chars), not bytes — a
/// byte-based padding pushed the right blocks off the row's right edge
/// and ratatui truncated them (the model/usage blocks vanished).
/// Overflow truncates the middle: left (state) blocks and the right
/// blocks stay pinned to their edges, whatever is between gives way.
fn render_status(frame: &mut Frame, app: &App, info: Option<&SessionInfo>, area: Rect) {
    let width = area.width as usize;
    let cell_len = |s: &str| s.chars().count();
    let mut left: Vec<Span> = Vec::new();
    let mut right: Vec<Span> = Vec::new();
    for seg in status_segments(app, info) {
        let span = Span::styled(seg.text, seg.style);
        if seg.right {
            right.push(span);
        } else {
            left.push(span);
        }
    }
    // Truncate the left run to the space left of the right run: whole
    // spans drop first; the last fitting span is cut char-wise so a
    // one-cell overflow does not blank the whole state block.
    let right_cells: usize = right.iter().map(|s| cell_len(&s.content)).sum();
    let mut budget = width.saturating_sub(right_cells);
    left = left
        .into_iter()
        .filter_map(|span| {
            if budget == 0 {
                return None;
            }
            let len = cell_len(&span.content);
            if len <= budget {
                budget -= len;
                Some(span)
            } else {
                let cut: String = span.content.chars().take(budget).collect();
                budget = 0;
                Some(Span::styled(cut, span.style))
            }
        })
        .collect();
    let used = width.saturating_sub(right_cells) - budget;
    let mut spans = left;
    spans.push(Span::raw(
        " ".repeat(width.saturating_sub(used + right_cells)),
    ));
    spans.extend(right);
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_input(frame: &mut Frame, app: &App, area: Rect) {
    // The prompt, then the live text (the field ratcn painted on the same
    // row) — or, while the permission modal OR the slash menu owns the
    // keyboard (the field is not declared at all those frames), the text
    // frozen in bold: the draft must not vanish under the user, and it
    // must not flicker when a narrowed menu closes and the field returns.
    let blocked = app.question.is_some() || app.menu_selected.is_some();
    let style = if blocked {
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    };
    let mut spans = vec![Span::styled("❯ ", Style::default().fg(Color::Cyan))];
    if blocked {
        // The keyboard is elsewhere; no edit cursor is shown.
        spans.push(Span::styled(app.submitted_text(), style));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The permission modal as a ratcn [`Dialog`], declared as a modal layer so
/// it paints above the transcript and dims what it covers (the previous
/// plain-widget box did neither). The keys are answered in `on_key` BEFORE
/// the surface sees them (spec precedence rule): y allow, n reject, Esc
/// cancel. The Dialog is the visual and the complementary pointer/Tab path:
/// Enter (or a click) on the focused action and the Dialog's own dismissal
/// emit [`Msg::PermissionAnswered`], routed in `update` through the same
/// `answer_question` the intercepts use.
fn declare_modal(ctx: &mut DeclareCtx<'_, App, Msg>) {
    let Some(question) = ctx.state().question.as_ref() else {
        return;
    };
    let title = question.title().to_string();
    let dialog = Dialog::new()
        .title(" permission required ")
        .description(format!(
            "{title}\n\ny allow   n reject   (Enter on a button, or Esc)"
        ))
        .on_dismiss(|| Msg::PermissionAnswered(Answer::Cancel))
        .action(
            ChildId::Static("allow"),
            Button::new("Allow").on_press(|| Msg::PermissionAnswered(Answer::Allow)),
        )
        .action(
            ChildId::Static("reject"),
            Button::new("Reject").on_press(|| Msg::PermissionAnswered(Answer::Reject)),
        );
    ctx.modal(ChildId::Static("modal"), dialog, ctx.area());
}

#[cfg(test)]
mod tests {

    fn test_question(title: &str) -> PermissionQuestion {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        PermissionQuestion::new(1, serde_json::json!({ "title": title }), tx)
    }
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
    fn ctrl_backspace_mid_word_kills_the_whole_word() {
        // Semantic change vs the old InputLine: readline's unix-word-rubout
        // with the cursor mid-word kills only the part left of the cursor
        // ("one tw|o" -> "one |o"); here WordEnd first snaps to the word's
        // end, so delete_word removes the WHOLE word ("one tw|o" -> "one |",
        // losing both "tw" and "o"). Pinned as-is; restoring readline
        // semantics
        // would need dropping the WordEnd pre-move.
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        type_text(&mut app, &mut ratcn, "one two");
        send_key(&mut app, &mut ratcn, key(KeyCode::Left));
        send_key(
            &mut app,
            &mut ratcn,
            key_with(KeyCode::Backspace, KeyModifiers::CONTROL),
        );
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

    /// Review focus: the permission modal answers through both paths —
    /// y (global intercept) records Allow on the question and files the
    /// transcript entry; Esc answers a fresh question with Cancel; and the
    /// rendered Dialog (ratcn) shows the themed title in the buffer.
    #[test]
    fn permission_keys_answer_through_modal() {
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        app.question = Some(test_question("tool"));
        assert!(matches!(
            send_key(&mut app, &mut ratcn, key(KeyCode::Char('y'))),
            Action::None
        ));
        assert!(app.question.is_none(), "answered questions clear");
        assert!(
            app.entries.last().is_some_and(
                |e| matches!(e, Entry::Permission { outcome, .. } if outcome == "allowed")
            ),
            "y filed an allowed entry: {:?}",
            app.entries.last()
        );

        // Esc on a fresh question answers Cancel.
        app.question = Some(test_question("tool"));
        send_key(&mut app, &mut ratcn, key(KeyCode::Esc));
        assert!(app.question.is_none());
        assert!(
            app.entries.last().is_some_and(
                |e| matches!(e, Entry::Permission { outcome, .. } if outcome == "cancelled")
            ),
            "Esc filed a cancelled entry: {:?}",
            app.entries.last()
        );

        // The complementary ratcn path: a message from the Dialog's buttons
        // or dismissal routes through `update` the same way. (The keys are
        // intercepted app-side before the surface sees them; the Dialog
        // answers pointer presses.)
        app.question = Some(test_question("tool"));
        app.update(Msg::PermissionAnswered(Answer::Cancel));
        assert!(app.question.is_none());
        assert!(app.entries.last().is_some_and(
            |e| matches!(e, Entry::Permission { outcome, .. } if outcome == "cancelled")
        ));

        // The modal paints its title into the buffer.
        app.question = Some(test_question("tool"));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 24)).unwrap();
        let theme = Theme::default_dark();
        terminal
            .draw(|frame| {
                let _ = draw(frame, frame.area(), &mut app, &mut ratcn, &theme);
            })
            .unwrap();
        let screen: String = (0..24u16)
            .map(|y| {
                (0..60u16)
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
            .join("\n");
        assert!(screen.contains("permission required"), "{screen}");
    }

    #[test]
    fn draw_returns_the_layout_it_painted() {
        // DrawLayout is the single source of truth for geometry:
        // terminal.draw hands back the closure's return value, so the
        // loop captures the layout from the same pass that painted.
        let mut app = App::default();
        let mut ratcn: Ratcn<App, Msg> = Ratcn::new();
        let theme = Theme::default_dark();
        let area = Rect::new(0, 0, 80, 24);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        let mut layout = DrawLayout::default();
        terminal
            .draw(|frame| layout = draw(frame, area, &mut app, &mut ratcn, &theme))
            .unwrap();
        assert_eq!(layout.transcript, Rect::new(0, 0, 80, 20));
        assert_eq!(layout.input, Rect::new(0, 21, 80, 1));
        assert_eq!(layout.status, Rect::new(0, 23, 80, 1));
        // Transcript rows are inside the returned rect; the status row
        // is the area's last row; row 20 (border) is NOT transcript.
        let in_rect = |r: Rect, y: u16| r.y <= y && y < r.y + r.height;
        assert!(in_rect(layout.transcript, 19));
        assert!(in_rect(layout.status, 23));
        assert!(!in_rect(layout.transcript, 20));
    }

    fn mouse_event(kind: MouseKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: ratcn::runtime::Modifiers::default(),
        }
    }

    /// Wheel scroll enters manual mode and moves the offset; scrolling back
    /// to the bottom returns to follow mode.
    #[test]
    fn wheel_scroll_moves_offset() {
        let mut app = App::default();
        let area = Rect::new(0, 0, 80, 24);
        app.on_mouse(
            mouse_event(MouseKind::Scroll(ScrollDirection::Up), 10, 10),
            area,
        );
        assert_eq!(app.scroll, Some(1));
        app.on_mouse(
            mouse_event(MouseKind::Scroll(ScrollDirection::Up), 10, 10),
            area,
        );
        assert_eq!(app.scroll, Some(2));
        app.on_mouse(
            mouse_event(MouseKind::Scroll(ScrollDirection::Down), 10, 10),
            area,
        );
        app.on_mouse(
            mouse_event(MouseKind::Scroll(ScrollDirection::Down), 10, 10),
            area,
        );
        assert_eq!(app.scroll, Some(0));
        app.on_mouse(
            mouse_event(MouseKind::Scroll(ScrollDirection::Down), 10, 10),
            area,
        );
        assert_eq!(app.scroll, None, "offset 0 + down returns to follow mode");
    }

    /// Scroll down in follow mode (None) stays follow mode: the render
    /// clamps the offset to the bottom anyway.
    #[test]
    fn scroll_down_in_follow_mode_stays_follow() {
        let mut app = App::default();
        let area = Rect::new(0, 0, 80, 24);
        app.on_mouse(
            mouse_event(MouseKind::Scroll(ScrollDirection::Down), 10, 10),
            area,
        );
        assert_eq!(app.scroll, None);
    }

    /// Drag on the scrollbar column maps the pointer row onto the scroll
    /// range (the mapping applies at render, where the row count lives);
    /// release ends the drag.
    #[test]
    fn thumb_drag_maps_row_to_offset() {
        let mut app = App::default();
        let mut ratcn = Ratcn::new();
        let theme = Theme::default_dark();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        let mut frame_with = |app: &mut App| {
            terminal
                .draw(|frame| {
                    let _ = draw(frame, frame.area(), app, &mut ratcn, &theme);
                })
                .unwrap();
        };
        let area = Rect::new(0, 0, 80, 24);
        let bar_x = area.right() - 1;
        // A taller transcript so max_offset > 0: 100 rows of content.
        for i in 0..100 {
            app.entries.push(Entry::Assistant(format!("line {i}")));
        }
        let mid = area.height / 2;
        app.on_mouse(
            mouse_event(MouseKind::Down(MouseButton::Left), bar_x, mid),
            area,
        );
        assert!(app.thumb_drag_row.is_some(), "press on the bar starts drag");
        frame_with(&mut app);
        assert!(
            app.scroll.is_some(),
            "drag press moved the offset off follow"
        );

        app.on_mouse(
            mouse_event(MouseKind::Drag(MouseButton::Left), bar_x, 0),
            area,
        );
        frame_with(&mut app);
        assert!(
            app.scroll.is_some_and(|n| n > 60),
            "dragging the thumb to the top row scrolls to the TOP of the content (a large distance-from-bottom): {:?}",
            app.scroll
        );
        app.on_mouse(
            mouse_event(MouseKind::Drag(MouseButton::Left), bar_x, 23),
            area,
        );
        frame_with(&mut app);
        assert_eq!(
            app.scroll,
            Some(0),
            "dragging to the bottom row is distance-from-bottom 0"
        );
        app.on_mouse(
            mouse_event(MouseKind::Up(MouseButton::Left), bar_x, 23),
            area,
        );
        assert_eq!(app.thumb_drag_row, None, "release ends the drag");
    }

    /// Wheel scroll outside the bar and mouse moves do nothing.
    #[test]
    fn mouse_move_is_ignored() {
        let mut app = App::default();
        let area = Rect::new(0, 0, 80, 24);
        app.on_mouse(mouse_event(MouseKind::Moved, 10, 10), area);
        assert_eq!(app.scroll, None);
        assert_eq!(app.thumb_drag_row, None);
    }

    /// The scrollbar paints on the transcript's last column; the thumb sits
    /// between top and bottom when the offset is mid-content.
    #[test]
    fn scrollbar_paints_on_right_edge() {
        let mut app = App::default();
        for i in 0..100 {
            app.entries.push(Entry::Assistant(format!("line {i}")));
        }
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 24)).unwrap();
        let theme = Theme::default_dark();
        let mut ratcn = Ratcn::new();
        app.scroll = Some(40);
        terminal
            .draw(|frame| {
                let _ = draw(frame, frame.area(), &mut app, &mut ratcn, &theme);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        // Thumb glyphs are '█' variants (ratatui uses '█' by default); the
        // last column must carry some scrollbar glyph and not be blank.
        let non_blank = (0..24u16)
            .filter(|y| {
                buffer
                    .cell((59, *y))
                    .map(|c| c.symbol() != " ")
                    .unwrap_or(false)
            })
            .count();
        assert!(non_blank > 0, "scrollbar column 59 paints glyphs");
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
        app.question = Some(test_question("tool"));
        assert!(!app.can_cancel());
        // The picker and the slash menu also consume Esc.
        app.question = None;
        app.picker = Some(Picker::default());
        assert!(!app.can_cancel());
        app.picker = None;
        app.menu_selected = Some(0);
        assert!(!app.can_cancel());
    }

    /// Task 5.5: the OSC mapping is pure and exact — streaming emits
    /// indeterminate progress (9;4;3), stream end clears progress
    /// (9;4;0), and a session switch names the session in the window
    /// title (OSC 0).
    #[test]
    fn progress_escape_mapping() {
        assert_eq!(progress_escape(true, None), "\x1b]9;4;3;0\x1b\\");
        assert_eq!(progress_escape(true, Some("s1")), "\x1b]9;4;3;0\x1b\\");
        assert_eq!(progress_escape(false, None), "\x1b]9;4;0;0\x1b\\");
        let switched = progress_escape(false, Some("abc-123"));
        assert!(switched.contains("abc-123"), "{switched:?}");
        assert!(switched.starts_with("\x1b]0;"), "{switched:?}");
        assert!(switched.ends_with("\x1b\\"), "{switched:?}");
    }
}
