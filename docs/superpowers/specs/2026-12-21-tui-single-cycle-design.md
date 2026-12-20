# buran-tui — one cycle: multi with a rich session view — design spec

- Date: 2026-12-21
- Status: implemented 2026-12-21
- Owner: @GamePad64 (Alexander)
- Supersedes: the single-session mode of buran-tui (pre-ADR 0016 default);
  amends ADR 0016 ("multi is opt-in")

## Goal

One TUI. `buran tui` starts the multi-session app (ADR 0016: TUI-owned
hub, one actor per session, Overview + tab bar). Focused sessions render
with the RICH single-mode view — markdown transcript, status bar, mouse
scroll, permission modal, spinner — instead of today's
plain-text session skeleton. The old single-session event loop is
deleted.

## Why (state of the code today)

Two parallel event loops with inverted feature sets:

- **single** (`main.rs::run_app`, ~460 lines + `ui.rs` 1966 lines):
  rich view, one session, its own AcpClient, no Overview/tabs.
- **multi** (`multi.rs::run_multi`): Overview + tabs + management, but
  the session view is a plain-text skeleton (self-declared "skeleton"
  in its module doc): no markdown, no status bar, no mouse, no modal —
  permission questions never render, only a badge.

The deciding fact: `session_actor` already translates hub
notifications into the same `ClientEvent` variants (`Text`, `UserText`,
`Question`, `PermissionResolved`, `ToolCallStarted`, `ToolCallFinished`,
`ToolCallOutput`, `Usage`) that `ui::App` consumes in single mode. The
rich view is a drop-in on top of actors, not a protocol rewrite.

## Architecture

- **One loop:** `run_multi` becomes the only event loop, called
  unconditionally by `main`.
- **Per-session view:** each `SessionSlot` owns a `ui::App` (the rich
  view state). On the event path, actor `ClientEvent`s drive that
  App's ingest methods (`append_assistant`, `push_user`,
  `push_tool_call`, `question`, Usage → `SessionInfo`) — the same
  calls `run_app` makes today, factored so the loop stays agnostic.
- **Rendering:** `Screen::Session(i)` renders via `ui::draw` on slot
  `i`'s App (markdown transcript, status bar with cwd/model/usage,
  mouse, permission modal, spinner). `Screen::Overview` and the tab
  bar are unchanged. Background sessions keep buffering into their
  Apps; the modal is visible only while that session is focused
  (the Overview badge policy of ADR 0016 stands).
- **Input:** the focused session's keys route to its App's `on_key`
  (the ratcn TextArea), not the flat `input: String`. Submit starts a
  turn through the actor, as `manager.prompt` does today.
- **CLI:** `buran tui` takes the union of both flag sets, all optional:
  `--hub <path>` (attach to a running hub instead of spawning one —
  the seam already exists in `AcpClient::spawn`/`locator::locate`;
  multi gains it by passing it into the manager instead of spawning),
  `--resume <id|latest>` (after hub wiring, load the session as a new
  focused tab via `session/load`), `--fork <id>` (resume + fork note,
  keeping the documented hub-dialect loss), `--agent <cmd>`.
  No `--multi` flag; no `--single`.
- **Startup resume:** `--resume`/`--fork` resolve against the hub
  catalog exactly as the single-mode client does (reuse the
  `AcpClient::spawn` resolve logic — "latest" → max-stem rule), then
  open as the focused session.
- **OSC progress escapes:** carried per focused session (OSC 9;4
  emitted on the focused session's streaming transitions). The QR
  overlay was dropped during implementation: `_buran/hubLink` lives on
  the socket-dialect hub only, unreachable from the TUI-owned HTTP hub
  child (rationale in the ADR 0016 amendment).

## Deleted

`main.rs::run_app`, `Step`, `switch_with_rollback`, the single-mode
`on_key`, and the `--multi` flag. `ui::App`/`ui::draw` move from
"the single app" to "a session's view" (they stay in `ui.rs`, public
for the render tests). `AcpClient::spawn`'s stdio-era remainder keeps
serving `--resume`/`--fork` resolution until the manager path
subsumes it; anything left dead after the move goes with it.

## Non-goals

- Reconnecting/detaching the hub mid-run; multiple hubs.
- Split panes, broadcast prompts (v1 non-goals of ADR 0016 remain).
- Subagent transcript filtering in the picker (ADR 0020 follow-up).
- Webui/mobile surfaces — unchanged.

## Testing

- Render tests (`tests/*_render.rs`) keep passing — `ui::draw` is
  untouched; they now cover the view inside multi too.
- New multi-level tests against `SessionManager::with_transports` +
  a scripted hub: ClientEvents land in the focused slot's App and
  render (markdown/tool-call/usage visible in the offscreen frame);
  permission question on a background session renders as a badge on
  Overview and as a modal only when focused; resume opens a focused
  tab; kill/rename still work with the App in the slot.
- Gate: `cargo fmt --check`, `cargo clippy -- -D warnings`,
  `cargo nextest run` (user instruction: nextest, not cargo test).

## Known risks

- `ui::App` assumes it talks to one `AcpClient` (turn handles,
  `switch_session` rollback). The actor path answers turns differently
  (`session_actor` owns the prompt request). Mitigation: the slot's App
  never calls the client; prompt submission goes through
  `manager.prompt`, and the App's streaming flag is driven by
  TurnEnded events, mirroring what `run_app` does with TurnHandle.
- Modal focus policy: a background session's Question parks in its App
  silently. The Overview badge (AwaitingPermission) is the only signal —
  same as today's multi; acceptable, recorded.
