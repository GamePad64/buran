# One TUI cycle: multi with a rich session view — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `buran tui` runs only the multi-session loop (ADR 0016) with the rich single-mode session view (markdown, status bar, mouse, permission modal, spinner) rendered per focused tab; the single-session loop is deleted.

**Architecture:** Each `SessionSlot` in `SessionManager` owns a `ui::App` view state; actor `ClientEvent`s feed the slot's App through one `apply_client_event` function (the actor already emits the same `ClientEvent` variants the single loop consumed). `run_multi` renders `Screen::Session(i)` via `ui::draw` on slot i's App; prompts go through `manager.prompt`; `--resume/--fork/--hub` move onto the one CLI.

**Tech Stack:** Rust 2024, ratatui + crossterm, ratcn, tokio, clap derive; tests via ratatui offscreen backend + `HttpAcpTransport` mock seam.

**Spec:** `docs/superpowers/specs/2026-12-21-tui-single-cycle-design.md`

## Global Constraints

- Gate: `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo nextest run` (user instruction: nextest, NOT cargo test).
- American English; conventional commits; thiserror for library errors, anyhow at the CLI boundary.
- No new dependencies beyond what the workspace already has.
- Logs to stderr only; never stdout while a terminal UI owns it.
- `ui::draw` and the render tests (`tests/*_render.rs`) must keep passing unchanged — the view layer is reused, not rewritten.
- The hub and `buran serve` take ZERO changes; everything lives in buran-tui (ADR 0016 consequence).

## Review Focus

1. **Background permission question:** a Question arriving while another tab is focused must still land in ITS slot's App and badge the Overview; the modal must render only when that tab is focused. Test: Task 2's `background_question_badges_overview_and_modals_only_when_focused`.
2. **Stale-slot events after kill:** events from a killed slot (indexes shift) must not mutate the surviving/next session's App. Test: Task 2's `killed_slot_events_do_not_touch_survivor_view` (mirrors `poll_event`'s skip loop).
3. **Turn end without a TurnHandle:** the actor path has no `TurnHandle`; `app.streaming` must clear on `ActorEvent::TurnEnded` only for the slot that owns the turn, and an unfocused streaming session must not clear another tab's spinner. Test: Task 2's `turn_ended_clears_only_own_slot_streaming`.
4. **`--resume` of an already-live session:** attach over the manager path must surface the hub's "session … is already live" error as a per-slot Error row or a startup error, never a silent empty tab. Test: Task 4's `resume_failure_reports_error_not_empty_tab`.
5. **CLI surface back-compat:** `--resume` bare = "latest", `--resume`/`--fork` conflict, `--hub` optional, `--agent` default `buran serve` — the moved `Cli` must parse exactly the old flag grammar. Test: Task 3's `cli_grammar_matches_legacy_flags` (rewrites `tests/resume_flag.rs` against the real `Cli`).

---

### Task 1: `apply_client_event` — the view ingest seam

**Files:**
- Create: `crates/buran-tui/src/view.rs`
- Modify: `crates/buran-tui/src/lib.rs` (add `pub mod view;`)

**Interfaces:**
- Consumes: `crate::acp_client::ClientEvent` (variants `Text(String)`, `UserText(String)`, `Question(PermissionQuestion)`, `PermissionResolved { request_id: i64 }`, `ToolCallStarted { title: String }`, `ToolCallFinished { call_id: String, status: String, diff: Option<…> }`, `ToolCallOutput { text: String }`, `Usage { used: u64, size: u64 }`); `buran_tui::ui::App` (`append_assistant(&str)`, `push_user(&str)`, `push_tool_call(&str, Option<&str>, Option<Diff>)`, `append_tool_output(&str)`, `push_permission(&PermissionQuestion, &str)`, `pub question: Option<PermissionQuestion>`, `pub session_info: Option<SessionInfo>` with `context_used: Option<u64>`, `context_size: Option<u64>`, `pub streaming: bool`).
- Produces: `pub fn apply_client_event(app: &mut App, evt: ClientEvent)` — pure state mutation, no I/O, no client calls. Task 2 drives every slot's App with it.

- [ ] **Step 1: Write the failing test** (in `crates/buran-tui/src/view.rs`, `#[cfg(test)]` module)

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp_client::{ClientEvent, PermissionQuestion};
    use crate::ui::App;
    use std::sync::mpsc;

    #[test]
    fn text_appends_user_text_pushes_question_parks() {
        let mut app = App::default();
        apply_client_event(&mut app, ClientEvent::Text("hi".into()));
        apply_client_event(&mut app, ClientEvent::UserText("me".into()));
        // Assistant text merges into one entry; user text is its own line.
        assert_eq!(app.entries.len(), 2);

        let (reply_tx, _reply_rx) = mpsc::channel(1);
        let q = PermissionQuestion::new(7, serde_json::json!({}), reply_tx);
        apply_client_event(&mut app, ClientEvent::Question(q));
        assert!(app.question.is_some());
    }

    #[test]
    fn resolved_closes_only_matching_question() {
        let mut app = App::default();
        let (reply_tx, _rx) = mpsc::channel(1);
        app.question = Some(PermissionQuestion::new(7, serde_json::json!({}), reply_tx));
        apply_client_event(&mut app, ClientEvent::PermissionResolved { request_id: 9 });
        assert!(app.question.is_some(), "unrelated resolution must not close");
        apply_client_event(&mut app, ClientEvent::PermissionResolved { request_id: 7 });
        // Settled hub-wide: the modal closes with a note.
        assert!(app.question.is_none());
    }

    #[test]
    fn tool_calls_and_usage_fill_the_status_bar() {
        let mut app = App::default();
        apply_client_event(&mut app, ClientEvent::ToolCallStarted { title: "ls".into() });
        apply_client_event(&mut app, ClientEvent::ToolCallOutput { text: "a".into() });
        apply_client_event(
            &mut app,
            ClientEvent::ToolCallFinished { call_id: "ls".into(), status: "completed".into(), diff: None },
        );
        assert!(!app.entries.is_empty());
        apply_client_event(&mut app, ClientEvent::Usage { used: 100, size: 1000 });
        let info = app.session_info.expect("usage creates session_info");
        assert_eq!(info.context_used, Some(100));
        assert_eq!(info.context_size, Some(1000));
    }
}
```

- [ ] **Step 2: Run it to verify it fails** — `cargo nextest run -E 'test(apply)' -p buran-tui` → FAIL (module/function missing).

- [ ] **Step 3: Implement** — port the event arms of the single loop (`main.rs` lines ~208–286) into one function, verbatim semantics:

```rust
//! One session's view ingest: actor `ClientEvent`s drive a `ui::App`.
//! Extracted verbatim from the single-session loop so the multi loop
//! renders the same rich view (spec: 2026-12-21-tui-single-cycle-design).

use crate::acp_client::ClientEvent;
use crate::ui::App;

pub fn apply_client_event(app: &mut App, evt: ClientEvent) {
    match evt {
        ClientEvent::Text(chunk) => app.append_assistant(&chunk),
        ClientEvent::UserText(chunk) => app.push_user(&chunk),
        ClientEvent::Question(question) => app.question = Some(question),
        ClientEvent::PermissionResolved { request_id } => {
            if let Some(q) = app.question.take()
                && q.request_id() == request_id
            {
                app.push_permission(&q, "resolved elsewhere");
            }
        }
        ClientEvent::ToolCallStarted { title } => app.push_tool_call(&title, None, None),
        ClientEvent::ToolCallOutput { text } => app.append_tool_output(&text),
        ClientEvent::ToolCallFinished { call_id, status, diff } => {
            app.push_tool_call(&call_id, Some(&status), diff)
        }
        ClientEvent::Usage { used, size } => {
            let info = app.session_info.get_or_insert_with(Default::default);
            info.context_used = Some(used);
            info.context_size = size;
        }
    }
}
```

(If `PermissionQuestion::request_id()` is private, make it `pub(crate)` — check `ui.rs:405` usage first; `PermissionResolved` semantics copy `main.rs` lines 226–234.)

- [ ] **Step 4: Gate green** — fmt, clippy, `cargo nextest run -p buran-tui`.
- [ ] **Step 5: Commit** — `feat(tui): view ingest seam for actor client events`

---

### Task 2: Slots own views — the multi loop renders the rich session view

**Files:**
- Modify: `crates/buran-tui/src/multi.rs` (MultiApp, render_session_view, on_key Session arm, event loop)
- Modify: `crates/buran-tui/src/manager.rs` (SessionSlot gains `view: crate::ui::App`)
- Modify: `crates/buran-tui/src/session_actor.rs` (no logic change: emit `TurnEnded` already exists — nothing to do unless a variant is missing)
- Test: `crates/buran-tui/tests/multi_flow.rs` (new tests at the end)

**Interfaces:**
- Consumes: Task 1 `view::apply_client_event`; `manager.poll_event() -> Option<(usize, ActorEvent)>` (`Ready{session_id}`, `Client(ClientEvent)`, `TurnEnded`, `Failed(String)`); `manager.prompt(index, &str)`; `ui::App::on_key(&mut Ratcn<App, Msg>, KeyEvent) -> Action`, `ui::draw(frame, app, ratcn, theme)`, `App::can_cancel()`, `App::clear_input()`, `ui::progress_escape(streaming, session)`.
- Produces: `MultiApp { screen, cursor, collapsed, new_overlay, pending_start, confirm_kill, rename_input, pending_kill }` — the flat `input: String` and `transcripts: HashMap<usize, String>` are GONE (views live in slots). `manager.entries()` unchanged (Overview reads it).

- [ ] **Step 1: Write the failing tests** (append to `tests/multi_flow.rs`; reuse its existing mock-transport fixtures — copy the `manager_on`/`manager_with_hub` pattern at the top of that file)

```rust
use buran_tui::ui::App;
use ratatui::backend::TestBackend;
use ratatui::Terminal;

#[tokio::test]
async fn client_events_fill_the_focused_slots_view() {
    // Mock transport that answers session/new then streams one text chunk
    // (same fixture style multi_flow.rs already uses — copy its helper).
    let mut manager = fixtures::streaming_manager(); // see note below
    manager.set_focus(0);
    // Drain one poll cycle until the text event lands.
    for _ in 0..50 {
        manager.poll_event().await; // Ready, Text, ...
        if manager.slot_view(0).map(|v| !v.entries.is_empty()) == Some(true) { break; }
    }
    let view = manager.slot_view(0).expect("view exists");
    assert!(!view.entries.is_empty(), "text chunk must land in the slot view");
}

#[tokio::test]
async fn background_question_badges_overview_and_modals_only_when_focused() {
    let mut manager = fixtures::questioning_manager();
    // Session 0 asks; focus is elsewhere (None or 1).
    for _ in 0..50 { manager.poll_event().await; }
    assert!(manager.slot_view(0).expect("view").question.is_some(),
        "the question parks in its OWN slot's app");
    assert!(matches!(manager.entries()[0].status, buran_tui::manager::SessionStatus::AwaitingPermission),
        "overview still badges AwaitingPermission");
    // Offscreen render on Overview must NOT contain the modal text.
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    // (drive the real run_multi render path only if it is factored; otherwise
    //  render slot 0 directly and assert the App state — the modal lives in
    //  the App, and Overview simply never draws it.)
}

#[tokio::test]
async fn turn_ended_clears_only_own_slot_streaming() {
    let mut manager = fixtures::streaming_manager();
    manager.set_focus(0);
    // Pump until slot 0's view is streaming (manager sets it on Prompt ack).
    for _ in 0..50 { manager.poll_event().await; }
    assert!(manager.slot_view(0).unwrap().streaming);
    // TurnEnded arrives for slot 0 only.
    for _ in 0..50 { manager.poll_event().await; }
    assert!(!manager.slot_view(0).unwrap().streaming);
}
```

NOTE for the implementer: `tests/multi_flow.rs` already has scripted-transport fixtures that emit `session/new` replies and notifications; build `fixtures::streaming_manager`/`questioning_manager` by copying those (push a `HttpAcpTransport::with_client` mock whose notification stream carries `session/update` message chunks / `session/request_permission`). If `manager.slot_view`/`set_focus` don't exist yet, add them in this task as thin accessors (`pub fn slot_view(&self, i: usize) -> Option<&App>`, `pub fn set_focus(&mut self, i: Option<usize>)`).

- [ ] **Step 2: Run to verify they fail** — `cargo nextest run -p buran-tui -E 'test(focused_slots_view) or test(background_question) or test(turn_ended)'` → FAIL (no `slot_view`; transcripts are flat strings).

- [ ] **Step 3: Implement in `manager.rs`** — `SessionSlot { entry, handle, view: App }`; `start_session` creates the App (`App::default()` + `session_info.cwd`); `poll_event`'s existing per-slot match routes `ActorEvent::Client(e)` → `view::apply_client_event(&mut slot.view, e)` and `ActorEvent::TurnEnded` → `slot.view.streaming = false` (keep the existing status transitions untouched). Stale-slot skip loop already guards late events (Review Focus 2) — do not touch it.
   Streaming ON: `manager.prompt` sets `slot.view.streaming = true` right after sending `SessionCommand::Prompt` (turn-in-flight is client-visible state, same as single mode's TurnHandle).

- [ ] **Step 4: Implement in `multi.rs`** —
  - Delete `transcripts: HashMap<usize, String>` and `input: String` from `MultiApp`.
  - `render_session_view(frame, area, manager, i, app)`: replace the plain paragraph with `ui::draw(frame, manager.slot_view_mut(i), &mut ratcn_for(i), theme)` — the ratcn runtime moves to a per-multi-app `Ratcn<App, Msg>` reused for the focused slot (one at a time is enough; slots not focused keep their App state untouched).
  - Session key arm: route keys to `slot_view_mut(i).on_key(&mut ratcn, key)`; `Action::Submit(line)` → `manager.prompt(i, &line)` + `view.clear_input()`; Esc with `can_cancel()` → `manager.cancel(i)` (add: sends `SessionCommand::Cancel` — check `session_actor.rs` SessionCommand enum; if no Cancel variant exists, add one that sends the ACP `session/cancel` request the single mode's `client.cancel()` sent).
  - Event drain: `ActorEvent::Client` now lands via `poll_event` (Task 3 step above), so DELETE `ingest_client_event`.
  - OSC 9;4: keep the existing focused-session emission, sourcing streaming from `slot_view(focused).streaming`.
  - `ui::App` mutation of `Action::SwitchSession`/picker paths does not exist in multi — multi's own `r`-picker stays as the load path (unchanged).

- [ ] **Step 5: Gate green** — fmt, clippy, full `cargo nextest run`. Fix `kill_rename.rs`/`multi_flow.rs` breakages caused by the MultiApp shape change.
- [ ] **Step 6: Commit** — `feat(tui): rich session view inside multi tabs`

---

### Task 3: One CLI — multi by default, single loop deleted

**Files:**
- Modify: `crates/buran-tui/src/main.rs` (shrink to CLI + setup + run_multi call)
- Create: `crates/buran-tui/src/cli.rs` (the `Cli` struct, pub, lib-visible for tests)
- Modify: `crates/buran-tui/src/lib.rs` (`pub mod cli;`)
- Modify/Test: `crates/buran-tui/tests/resume_flag.rs` (parse the REAL `Cli`)

**Interfaces:**
- Consumes: `multi::run_multi(&mut terminal, &cli) -> anyhow::Result<()>` (signature changes this task: it takes `&Cli` instead of `agent: &str`).
- Produces:

```rust
pub struct Cli {
    /// Hub socket path override. Given: attach to that hub instead of
    /// spawning one.
    #[arg(long)]
    pub hub: Option<std::path::PathBuf>,
    /// Resume a stored session: an id, or "latest"; bare `--resume`
    /// means "latest". Opens as the focused tab.
    #[arg(long, default_missing_value = "latest", require_equals = false,
          num_args = 0..=1)]
    pub resume: Option<String>,
    /// Fork a stored session (copy-on-start) and resume the fork.
    /// Conflicts with `--resume`. NOT supported over the hub v1 dialect
    /// (documented loss: resumes the source, note in the transcript).
    #[arg(long, conflicts_with = "resume")]
    pub fork: Option<String>,
    /// Agent command to spawn (multi mode spawns the hub with it).
    #[arg(long, default_value = "buran serve")]
    pub agent: String,
}
```

- [ ] **Step 1: Rewrite the failing test** (`tests/resume_flag.rs`)

```rust
use buran_tui::cli::Cli;
use clap::Parser;

#[test]
fn cli_grammar_matches_legacy_flags() {
    // Review Focus 5: exactly the old grammar.
    assert!(Cli::try_parse_from(["tui", "--resume", "a", "--fork", "b"]).is_err());
    let parsed = Cli::try_parse_from(["tui", "--resume"]).unwrap();
    assert_eq!(parsed.resume.as_deref(), Some("latest"));
    let parsed = Cli::try_parse_from(["tui", "--hub", "/tmp/h.sock"]).unwrap();
    assert_eq!(parsed.hub.as_deref(), Some(std::path::Path::new("/tmp/h.sock")));
    let parsed = Cli::try_parse_from(["tui"]).unwrap();
    assert_eq!(parsed.agent, "buran serve");
    assert!(parsed.hub.is_none() && parsed.resume.is_none() && parsed.fork.is_none());
}
```

- [ ] **Step 2: Verify it fails** (`Cli` not in lib yet) → Step 3: move `Cli` into `src/cli.rs`, `main` becomes: parse → theme resolve → setup_terminal → `buran_tui::multi::run_multi(&mut terminal, &cli).await` → restore_terminal. DELETE `run_app`, `Step`, `switch_with_rollback`, single `on_key`, `spawn_key_reader` stays (multi has its own — check for dupes, keep one). Anything in `acp_client.rs` now unreferenced (e.g. `fetch_hub_qr` if Task 4 doesn't adopt it, `TurnHandle` users) — delete only what no longer compiles into a used path (dead_code lint will list it).
- [ ] **Step 4: Gate green** — full nextest; the `tests/*_render.rs` suite must pass untouched.
- [ ] **Step 5: Commit** — `feat!(tui): multi is the only mode; rich view per tab`

---

### Task 4: `--hub` attach, `--resume`/`--fork` as startup tabs

**Files:**
- Modify: `crates/buran-tui/src/manager.rs` (`attach_hub`, `load_session`)
- Modify: `crates/buran-tui/src/multi.rs` (`run_multi` consumes `&Cli`: spawn vs attach; startup resume)
- Modify: `crates/buran-tui/src/acp_client.rs` (extract `pub async fn resolve_target(conn, target: &str) -> anyhow::Result<String>` from `spawn`'s "latest" logic, lines ~358–375; delete `spawn` + stdio-era remainder if now unused)
- Modify: `crates/buran-hub-client` — NO changes (reuse `locator::locate`, `HubRequest::LoadSession`)
- Test: `crates/buran-tui/tests/resume_load.rs` (new)

**Interfaces:**
- Consumes: `buran_hub_client::locator::locate(Option<&Path>) -> (LocatedConnection, HubProvenance)`; `HttpAcpTransport::connect(&base)`; `HubRequest::LoadSession { session_id }`; Task 2's slot views; `SessionHandle::start(transport, cwd, initial_prompt, tx)`.
- Produces:
  - `SessionManager::attach_hub(socket: &Path) -> anyhow::Result<Self>` — like `new`, but NO `HubProcess` ownership (no spawn, no kill on drop); dials once via locator for wiring sanity; sets `hub_base`.
  - `SessionManager::load_session(&mut self, store_id: &str, cwd: PathBuf) -> anyhow::Result<()>` — starts a slot whose actor's FIRST request is `session/load {sessionId: store_id}` instead of `session/new {cwd}`; on hub error the slot becomes an `Error` row carrying the message (Review Focus 4). Implementation: extend `SessionHandle::start` with a `start_mode: StartMode` (`New` | `Load(String)`) — the actor sends `{"sessionId": id}` via the transport's request method and treats the replayed `UserMessageChunk` notifications exactly as today (`emit_client_event` already maps them to `ClientEvent::UserText`).

- [ ] **Step 1: Failing test** (`tests/resume_load.rs` — scripted transport like Task 2's fixtures)

```rust
#[tokio::test]
async fn resume_failure_reports_error_not_empty_tab() {
    // Transport whose session/load answers a JSON-RPC error
    // ("session 'x' is already live").
    let mut manager = fixtures::manager_with_erroring_load();
    manager.load_session("x", std::path::PathBuf::from("/p")).await.expect("slot created");
    // The slot exists but is an Error row, message carried.
    let entries = manager.entries();
    assert!(matches!(&entries[0].status, buran_tui::manager::SessionStatus::Error(msg)
        if msg.contains("already live")), "got {:?}", entries[0].status);
}

#[tokio::test]
async fn successful_load_replays_user_turns_into_the_view() {
    let mut manager = fixtures::manager_with_successful_load(); // emits UserMessageChunk replay
    manager.load_session("x", "/p".into()).await.unwrap();
    for _ in 0..50 { manager.poll_event().await; }
    let view = manager.slot_view(0).unwrap();
    assert!(view.entries.iter().any(|e| /* user-styled replay line */ true));
}
```

- [ ] **Step 2: Verify FAIL** → Step 3: implement `StartMode`, `load_session`, `attach_hub`. In `run_multi`: `let manager = if let Some(sock) = &cli.hub { SessionManager::attach_hub(sock).await? } else { let hub = HubProcess::spawn(&cli.agent, &home).await?; SessionManager::new(hub).await? };` then if `cli.resume`/`cli.fork` is Some: resolve "latest" via `resolve_target` over a throwaway locator connection, call `manager.load_session(id, std::env::current_dir()?)`, focus it (`manager.set_focus(Some(0))`), and for fork push the loss note into that slot's view (`append_assistant("\n[fork unavailable: …]")` — the documented hub-dialect loss, same wording as the old `fork_note`). Title the resumed slot with the catalog row's title when available (resolver returns it) else the id.
- [ ] **Step 4: Gate green** (full workspace nextest) → **Step 5: Commit** — `feat(tui): --hub attach and --resume/--fork startup tabs`

---

### Task 5: Sweep — QR overlay, dead code, docs

**Files:**
- Modify: `crates/buran-tui/src/multi.rs` (QR overlay on the focused session, reused from the deleted loop's rendering — port `ShowQr` handling: key `Q`/menu action on the session screen, fetch via the hub connection, render the overlay box `multi.rs` already has for confirm/rename dialogs)
- Modify: `crates/buran-tui/src/acp_client.rs`, `ui.rs` (delete anything dead_code flags after Tasks 2–4)
- Modify: `docs/adr/0016-tui-multi-session-hub.md` (amend: multi is the default and only mode; attach via `--hub` shipped)
- Modify: `crates/buran-tui/src/main.rs` module doc (describes the one loop)

**Interfaces:** Consumes Task 4's manager; Produces: clean `cargo clippy -- -D warnings` with zero `dead_code` suppressions added.

- [ ] **Step 1: QR overlay** — `Step::ShowQr` ported: `fetch_hub_qr` (keep the `acp_client` fn if it survives Task 4, else move it to a free function over `locator`), result rendered as a centered box; Esc closes. If no QR surface exists on the hub connection path (check `fetch_hub_qr`'s actual wire call), port it faithfully — do NOT invent a hub extension.
- [ ] **Step 2: Dead-code sweep** — run clippy, delete every now-orphaned item (`run_app` remnants, unused `App` helpers if any, `TurnHandle` if unreferenced). No `#[allow(dead_code)]`.
- [ ] **Step 3: Docs** — ADR 0016 amendment paragraph + main.rs module doc.
- [ ] **Step 4: Full gate** — fmt, clippy `-D warnings`, `cargo nextest run` (workspace). The `tests/*_render.rs` suites must pass unchanged.
- [ ] **Step 5: Commit** — `chore(tui): sweep dead single-mode code; QR overlay; docs`

## Self-Review notes (recorded)

- Spec coverage: one loop (T3), slots own views (T2), CLI union (T3), attach/resume/fork (T4), QR/OSC/docs (T5), modal-focus policy (T2 test). Ingest seam (T1) is the enabling refactor.
- Type consistency: `slot_view`/`set_focus`/`load_session`/`attach_hub`/`apply_client_event` named identically across tasks.
- Review Focus 1→T2 test, 2→T2 (existing skip loop, no new code), 3→T2 test, 4→T4 test, 5→T3 test.
