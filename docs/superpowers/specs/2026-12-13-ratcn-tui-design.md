# ratcn as the buran-tui component system — design

Date: 2026-12-13
Status: approved in chat, awaiting implementation
Owner: @GamePad64 (Alexander)

## Goal

Make buran-tui a full-featured TUI by adopting [ratcn](https://github.com/kristoferlund/ratcn)
(0.2.0) as its component library: interactive, themed components (Input/TextArea,
List/Select, Dialog, Toaster) instead of hand-rolled Paragraph lists, plus a
theme system with presets configurable from config.toml.

## Non-goals

- Rewriting the transcript: it stays our own Paragraph-based renderer — it is
  content, not an interactive component.
- Touching `buran serve` / ACP layers: this is TUI-binary-only.
- Replacing the ACP client or event plumbing.

## Version & compatibility policy

- Pin exact `ratcn = "=0.2.0"` — the crate is a preview release with an
  unstable API; upgrades are deliberate code-edit events, not silent bumps.
- Feature set: `--features crossterm` (buran-tui owns its event loop on a
  crossterm backend via ratatui 0.30 / crossterm 0.29; do NOT adopt the
  `termina` session — our terminal setup stays ours).
- MSRV: ratcn needs 1.88; buran's policy is "latest stable", so no action.
- crossterm version unification between ratcn and ratatui is verified at the
  first build; if they disagree on crossterm 0.29, stop and re-evaluate
  rather than vendoring forks.

## Architecture

ratcn's interaction runtime (`Ratcn::render` / `Ratcn::handle_event`) becomes
the TUI's input/render spine, in an Elm-style split:

- **State**: the existing `App` stays the single app state (transcript entries,
  streaming flag, session/permission state).
- **Msg**: a new app-wide `enum Msg` replaces `Action` as the event currency.
  Components emit Msg via ratcn callbacks; global keys (Ctrl+C/q quit,
  Ctrl-R picker toggle, Esc cancel semantics, permission y/n) stay ours,
  handled in `State::update` after `handle_event` returns `Emit`.
- **Render**: the frame function declares components through
  `ratcn.render(frame, area, &state, &theme, |ctx| ...)`; the transcript is
  still rendered directly with ratatui widgets inside the same layout.

The `InputLine` extraction (PR #11, already merged scope) is superseded by
ratcn's Input/TextArea, which ships the same readline keys natively
(Ctrl+W, Alt+Backspace, Ctrl+K, word motions). Our `input_line.rs` is deleted
in the migration step, not kept in parallel.

## Components mapping

| Current | Becomes |
|---|---|
| `input_line.rs` + manual `on_key` edit arms | ratcn Input/TextArea (readline keys built in) |
| Session picker (`Picker` + `List`) | ratcn List, opened/closed by our Msg |
| Slash-command menu (`render_menu` + `List`) | ratcn Select (value-keyed rows) or List |
| Permission modal (`render_modal`, y/n/Esc) | ratcn Dialog; keys stay ours via Msg |
| Status line | plain ratatui Paragraph (unchanged) |
| Tool-call toasts / notices (future) | ratcn ToasterWidget |

## Theming

- `Theme` from a ratcn preset; default `default_dark`.
- Config: `theme = "catppuccin"` (any of `Theme::presets()` names) in the
  `[tui]` section of config.toml; unknown name → error at startup with the
  valid list.
- Custom palettes later: `const fn` over a preset (ratcn pattern); not in the
  first pass.

## Testing

- TestBackend render tests keep working: they call the same frame function,
  which now goes through `ratcn.render`. Assertions on rendered text stay
  valid (marker " > ", row text, footers).
- Interaction tests shift from `App::on_key(KeyEvent)` to
  `handle_event` → `Msg` → `update` triples; the existing key-driven tests
  (kill-word, Alt+Enter, menu wrap) are rewritten against the new path with
  the same expectations.
- No HTTP/ACP surface changes, so no new integration scope.

## Stages (each ends green: tests + clippy -D warnings + fmt)

1. **Wire-up**: add pinned dep, construct runtime + default theme, render an
   empty component tree; existing UI unchanged visually.
2. **Input**: replace InputLine + edit arms with ratcn Input/TextArea; port
   edit tests; delete `input_line.rs`.
3. **Lists**: picker → ratcn List, slash menu → Select/List; keep wrap +
   scroll behavior (tests from PR #11 ported).
4. **Dialog**: permission modal → ratcn Dialog; y/n/Esc via Msg.
5. **Theme + config**: presets, `theme = ...` config key, startup error on
   unknown name.

## Risks

- Preview API churn: accepted consciously (pinned version, edit-on-upgrade).
- Two event sources (our global keys vs component keys) need a clear
  precedence rule: global intercepts first (quit, picker toggle, modal
  answers), components get the rest. Documented in code at the update fn.
- TestBackend compatibility with ratcn's paint path is verified in stage 1;
  if it cannot render offscreen, the runtime approach is revisited before
  further stages.
