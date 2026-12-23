//! Overview overlays (plan Tasks 8–9) as ratcn `Dialog` components.
//!
//! One small `Ratcn` engine owns the whole overlay surface: the runtime
//! provides focus (Tab between fields), click handling (buttons commit),
//! and keyboard routing — the hand-rolled per-key state machines this
//! module replaces needed a bespoke `on_key` enum per dialog.
//!
//! The dialogs stay app-owned state: [`OverlayState`] holds the draft
//! buffers, the components read them and emit [`OverlayMsg`]s, the loop
//! applies them. Exactly the pattern `ui.rs` uses for the permission
//! Dialog. Submit buttons capture the draft values at declaration time —
//! the declare closure runs every frame, so the captured value is the
//! one on screen.

use std::path::PathBuf;

use ratcn::runtime::{ChildId, DeclareCtx, ModalState, Ratcn};
use ratcn::{Button, Dialog, Input, InputState};

/// Which overlay is up, if any. The engine renders exactly one.
#[derive(Debug, Clone, Default)]
pub struct OverlayState {
    /// New-session dialog: the cwd field and the optional prompt field.
    pub new_session: Option<NewSessionDraft>,
    /// Kill confirmation for session slot `usize`.
    pub confirm_kill: Option<usize>,
    /// Rename dialog for session slot `usize`.
    pub rename: Option<RenameDraft>,
    /// ratcn's modal stack: which dialog id is open, and the focus to
    /// restore when it closes. Bound to the engine via `Ratcn::modals`.
    pub modals: ModalState,
    /// The runtime-held focus path, bound via `Ratcn::focus`: without it
    /// Tab moves are lost between frames and typing always lands in the
    /// dialog's first field.
    pub focus: ratcn::runtime::FocusState,
    /// The fork checkbox's Tooltip stays open after a click/focus
    /// (keyboard-visible variant); cleared when the dialog closes.
    pub fork_tip_open: bool,
}

/// The new-session dialog's editable fields. Prompt stays a plain
/// `InputState`: emptiness at submit time decides bare-vs-prompted.
#[derive(Debug, Clone)]
pub struct NewSessionDraft {
    pub cwd: InputState,
    pub prompt: InputState,
    /// When set, "Start" forks the project's latest stored session (a
    /// copy-on-start conversation) instead of opening a fresh one.
    pub fork_latest: bool,
}

/// The rename dialog's editable field.
#[derive(Debug, Clone)]
pub struct RenameDraft {
    pub session_index: usize,
    pub title: InputState,
}

/// Messages the overlay dialogs emit.
#[derive(Debug, Clone)]
pub enum OverlayMsg {
    /// New-session fields edited.
    NewCwdChanged(InputState),
    NewPromptChanged(InputState),
    /// Enter in the prompt field or the Start button: start it.
    NewSubmitted {
        cwd: String,
        prompt: Option<String>,
    },
    /// The fork checkbox flipped.
    NewForkChanged(bool),
    /// Any new-session dismiss (Esc, Cancel button).
    NewCancelled,
    /// The kill dialog's Kill button (Enter on it commits).
    KillConfirmed(usize),
    KillCancelled,
    /// Rename field edited.
    RenameChanged(InputState),
    RenameCommitted {
        index: usize,
        title: String,
    },
    RenameCancelled,
    /// The runtime moved focus (Tab, click); store the new path.
    FocusMoved(ratcn::runtime::FocusState),
}

/// Declares whichever dialog is open. Public for the tests.
pub fn declare_overlay(ctx: &mut DeclareCtx<'_, OverlayState, OverlayMsg>) {
    let state = ctx.state().clone();
    if let Some(draft) = &state.new_session {
        // Capture the visible draft for the submit button: the declare
        // closure runs every frame, so the button's message always
        // carries what is on screen.
        let cwd = draft.cwd.value().to_owned();
        let prompt = draft.prompt.value().to_owned();
        let dialog = Dialog::new()
            .title(" new session ")
            .outer_width(64)
            .content(3, |ctx: &mut DeclareCtx<'_, OverlayState, OverlayMsg>| {
                // Two one-row Input wells: cwd, then prompt. Tab walks
                // between them (the Dialog's scope wraps).
                let [cwd_row, prompt_row, fork_row] = ratatui::layout::Layout::vertical([
                    ratatui::layout::Constraint::Length(1),
                    ratatui::layout::Constraint::Length(1),
                    ratatui::layout::Constraint::Length(1),
                ])
                .areas(ctx.area());
                ctx.component(
                    ChildId::Static("new-cwd"),
                    Input::new().value(
                        |s: &OverlayState| &s.new_session.as_ref().expect("dialog open").cwd,
                        OverlayMsg::NewCwdChanged,
                    ),
                    cwd_row,
                );
                ctx.component(
                    ChildId::Static("new-prompt"),
                    Input::new().value(
                        |s: &OverlayState| &s.new_session.as_ref().expect("dialog open").prompt,
                        OverlayMsg::NewPromptChanged,
                    ),
                    prompt_row,
                );
                // The fork toggle: checked Start forks the project's
                // latest stored session instead of opening a fresh one.
                ctx.component(
                    ChildId::Static("new-fork"),
                    ratcn::Checkbox::new("fork the project's latest session").checked(
                        |s: &OverlayState| s.new_session.as_ref().expect("dialog open").fork_latest,
                        OverlayMsg::NewForkChanged,
                    ),
                    fork_row,
                );
            })
            .action(
                ChildId::Static("new-cancel"),
                Button::new("Cancel")
                    .secondary()
                    .on_press(|| OverlayMsg::NewCancelled),
            )
            .action(
                ChildId::Static("new-start"),
                Button::new("Start").on_press(move || OverlayMsg::NewSubmitted {
                    cwd: cwd.clone(),
                    prompt: (!prompt.is_empty()).then_some(prompt.clone()),
                }),
            )
            .on_dismiss(|| OverlayMsg::NewCancelled);
        ctx.modal(ChildId::Static("new-session"), dialog, ctx.area());
        return;
    }
    if let Some(index) = state.confirm_kill {
        let dialog = Dialog::new()
            .title(" kill session ")
            .description("The session's process will be stopped. This cannot be undone.")
            .action(
                ChildId::Static("kill-cancel"),
                Button::new("Cancel")
                    .secondary()
                    .on_press(|| OverlayMsg::KillCancelled),
            )
            .action(
                ChildId::Static("kill-confirm"),
                Button::new("Kill").on_press(move || OverlayMsg::KillConfirmed(index)),
            )
            .on_dismiss(|| OverlayMsg::KillCancelled);
        ctx.modal(ChildId::Static("confirm-kill"), dialog, ctx.area());
        return;
    }
    if let Some(draft) = &state.rename {
        let title = draft.title.value().to_owned();
        let title_for_submit = title.clone();
        let index = draft.session_index;
        let dialog = Dialog::new()
            .title(" rename ")
            .outer_width(64)
            .content(
                1,
                move |ctx: &mut DeclareCtx<'_, OverlayState, OverlayMsg>| {
                    ctx.component(
                        ChildId::Static("rename-title"),
                        Input::new()
                            .value(
                                |s: &OverlayState| &s.rename.as_ref().expect("dialog open").title,
                                OverlayMsg::RenameChanged,
                            )
                            .on_submit(move || OverlayMsg::RenameCommitted {
                                index,
                                title: title_for_submit.clone(),
                            }),
                        ctx.area(),
                    );
                },
            )
            .action(
                ChildId::Static("rename-cancel"),
                Button::new("Cancel")
                    .secondary()
                    .on_press(|| OverlayMsg::RenameCancelled),
            )
            .action(
                ChildId::Static("rename-ok"),
                Button::new("Rename").on_press(move || OverlayMsg::RenameCommitted {
                    index,
                    title: title.clone(),
                }),
            )
            .on_dismiss(|| OverlayMsg::RenameCancelled);
        ctx.modal(ChildId::Static("rename"), dialog, ctx.area());
    }
}

impl OverlayState {
    /// The engine for the overlay surface: modals bound so routing
    /// pauses while the state's stack and the retained tree disagree.
    pub fn engine() -> Ratcn<OverlayState, OverlayMsg> {
        Ratcn::new()
            .modals(|s: &OverlayState| &s.modals)
            .focus(|s: &OverlayState| &s.focus, OverlayMsg::FocusMoved)
    }

    /// Open the new-session dialog prefilled with `cwd`.
    pub fn open_new_session(&mut self, cwd: PathBuf, focus: &mut ratcn::runtime::FocusState) {
        self.new_session = Some(NewSessionDraft::new(cwd));
        let _ = self.modals.open(ChildId::Static("new-session"), focus);
    }

    /// Open the kill confirmation for slot `index`.
    pub fn open_confirm_kill(&mut self, index: usize, focus: &mut ratcn::runtime::FocusState) {
        self.confirm_kill = Some(index);
        let _ = self.modals.open(ChildId::Static("confirm-kill"), focus);
    }

    /// Open the rename dialog for slot `index` with `current` prefilled.
    pub fn open_rename(
        &mut self,
        index: usize,
        current: &str,
        focus: &mut ratcn::runtime::FocusState,
    ) {
        self.rename = Some(RenameDraft::new(index, current));
        let _ = self.modals.open(ChildId::Static("rename"), focus);
    }
}

impl NewSessionDraft {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd: InputState::new(cwd.to_string_lossy().into_owned()),
            prompt: InputState::default(),
            fork_latest: false,
        }
    }
}

impl RenameDraft {
    pub fn new(session_index: usize, current: &str) -> Self {
        Self {
            session_index,
            title: InputState::new(current.to_string()),
        }
    }
}
