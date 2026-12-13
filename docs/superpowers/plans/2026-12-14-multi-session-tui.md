# Multi-session TUI Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** FleetView-style parallel session management in `buran-tui`: one TUI-owned `buran serve --listen` hub, one hclient ACP connection per session, two-screen UI (Overview + Session).

**Architecture:** The TUI spawns a single hub child (`--multi` opt-in) and talks ACP-over-HTTP to it through a thin hclient POST+SSE client that mirrors the `agent-client-protocol-http` wire format (the official client crate is reqwest-locked and therefore unusable — verified 2026-12-14, `client.rs:from_http_client`). A `SessionHandle` actor per session feeds `UiEvent`s to the existing UI event loop; Overview groups live sessions by cwd.

**Tech Stack:** hclient (+SSE), agent-client-protocol 5, ratatui 0.30 / crossterm, tokio.

**Spec:** `docs/superpowers/specs/2026-12-14-multi-session-tui-design.md`

## Global Constraints

- No reqwest or any HTTP client except hclient; no hand-rolled SSE parsing (AGENTS.md).
- `cargo clippy -- -D warnings` and `cargo fmt --check` must pass; edition 2024, American English.
- Do not touch `crates/buran` (serve) — zero changes to the hub binary; single-session TUI path must stay byte-identical in behavior.
- Never write to the ACP stdout channel; logs to stderr only.
- No MSRV pin; rust-toolchain.toml stays `channel = "stable"`.

## Review Focus

1. **Hub child outliving the TUI** (orphaned hub holding MCP children): the plan kills the child on drop AND on panic of the manager task — test pins "TUI drop kills hub" (Task 4).
2. **Two permissions racing into one modal**: a background session's permission arriving while the focused session's modal is open must queue as a badge, never replace the open modal — pinned in Task 7.
3. **SSE reconnect storm**: a dead session actor must not spin-reconnect; a single failure transitions status once and stops — pinned in Task 5.
4. **cwd mismatch**: `newSession { cwd }` to a path the hub cannot chdir into must produce an `Error` row, not a silently mis-cwd'd session — pinned in Task 5.
5. **Initial prompt sent before `initialize` completes**: the new-session overlay must wait for the ready signal before sending `prompt`, or the prompt is lost — pinned in Task 5.

---

### Task 1: Spike — hclient ACP-over-HTTP client vs real `serve --listen` (gate)

**Files:**
- Create: `crates/buran-tui/tests/acp_http_spike.rs` (throwaway probe, labeled as spike in its header comment)
- Modify: `crates/buran-tui/Cargo.toml` (add `hclient = { workspace = true }` — mirror `crates/buran/Cargo.toml:21` but with the features TUI needs: `"default-transport", "json", "sse"`; add `hclient-mock` to dev-deps mirroring `crates/buran/Cargo.toml:31`)

**Interfaces:**
- Produces: proof (or refutation) that POST `/acp` + GET `/acp` SSE over hclient completes a full ACP round trip against `buran serve --listen`. This task's output is a written verdict in the spike file header and the `ClientCore` design (Task 2). **If the wire format cannot be replicated on hclient, STOP and re-open the transport decision with the owner.**

- [ ] **Step 1: Read the wire format** from the vendored crate source: `~/.cargo/registry/src/*/agent-client-protocol-http-5.3.0/src/` — `protocol.rs` (frame encoding), `http_server.rs` (route shapes: POST body/response wrapping, SSE event payload format), `websocket_server.rs` (whether WS is optional or required for notifications). Write the observed format as a comment block in the spike test file.

- [ ] **Step 2: Write the spike test** — spawn `cargo run -p buran -- serve --listen 127.0.0.1:0` as a child... note `--listen` takes an explicit `SocketAddr`; pick a free port first with `std::net::TcpListener::bind("127.0.0.1:0")`, read its port, drop the listener, then spawn. Then over hclient: `GET /health` (expect 200), `POST /acp` with the `initialize` JSON-RPC request (read response envelope), open the SSE stream, `POST` `session/new`, assert a `session/update`-capable connection exists by sending `prompt` with a trivial message and asserting **either** an SSE notification arrives or that the response envelope documents where notifications go. Use `hclient::sse::{SseStream, SseEvent}` for the GET stream — no hand-rolled parsing.

```rust
// Header comment MUST say: "Spike (ADR 0015 gate) — throwaway probe;
// if Task 1 passes, this file graduates into transport tests in Task 2."
#[tokio::test]
#[ignore = "spike: needs a built buran binary; run with `cargo test -p buran-tui --test acp_http_spike -- --ignored`"]
async fn full_acp_round_trip_over_hclient() {
    let port = free_port();
    let mut hub = std::process::Command::new(env!("CARGO_BIN_EXE_buran")) // requires buran in the same workspace build; if unavailable, use a prebuilt path
        .args(["serve", "--listen", &format!("127.0.0.1:{port}")])
        .spawn()
        .expect("spawn hub");
    defer_kill(&mut hub); // helper at file bottom: kill on scope exit
    let client = hclient_client(); // Client::new() with default-transport
    // 1. health
    // 2. initialize via POST /acp
    // 3. session/new via POST /acp
    // 4. SSE GET /acp: assert stream opens; send prompt; expect notification frames
}
```

- [ ] **Step 3: Run it** — `cargo test -p buran-tui --test acp_http_spike -- --ignored --nocapture`.
- [ ] **Step 4: Write the verdict** at the top of the file: format observed, what hclient could and could not express, and the `ClientCore` seam shape Task 2 should use (e.g. "one SSE GET per connection carries all notifications; POST responses carry responses only").
- [ ] **Step 5: Commit** — `git commit -m "chore(tui): wire-format spike for hclient ACP-over-HTTP (ADR 0015 gate)"`.

---

### Task 2: `transport.rs` — hclient ACP-over-HTTP client

**Files:**
- Create: `crates/buran-tui/src/transport.rs`
- Test: keep `tests/acp_http_spike.rs` (now a real test, `#[ignore]` removed if the hub binary can be referenced; otherwise keep ignored and add unit tests with `hclient-mock`)

**Interfaces:**
- Produces:
```rust
pub struct HttpAcpTransport { /* ... */ }
impl HttpAcpTransport {
    /// base_url like "http://127.0.0.1:PORT"
    pub async fn connect(base_url: &str) -> anyhow::Result<Self>;
    /// Send one JSON-RPC request (serde_json::Value), await its response Value.
    pub async fn request(&self, method: &str, params: serde_json::Value) -> anyhow::Result<serde_json::Value>;
    /// Subscribe to the server→client notification stream (SSE GET /acp).
    /// Multiple calls return the same underlying stream fanned out.
    pub fn notifications(&self) -> tokio::sync::mpsc::Receiver<serde_json::Value>;
    pub fn health(&self) -> impl Future<Output = anyhow::Result<()>> + '_;
}
```
- Consumes: hclient `Client` (default-transport), `hclient::sse::{SseStream, SseEvent}`.

- [ ] **Step 1: Unit tests with `hclient-mock`** — `MockTransport::push_response` for POST request/response framing (JSON-RPC id correlation: two in-flight requests get their own responses back, not swapped); `push_response_frames` for SSE frames carrying notifications; `push_response_frames_then_error` → `request` returns an error, `notifications` channel closes.

- [ ] **Step 2: Run** `cargo test -p buran-tui --lib transport` — expect FAIL (module missing).
- [ ] **Step 3: Implement** `HttpAcpTransport` per the spike verdict: POST requests with incrementing ids and an id→oneshot map; one SSE GET whose events are demuxed — `id`-bearing messages resolve pending oneshots, notifications go to the mpsc fan-out.
- [ ] **Step 4: Run tests** — PASS. Also run the spike integration test if runnable.
- [ ] **Step 5: Commit** — `feat(tui): hclient ACP-over-HTTP transport`.

---

### Task 3: `session_actor.rs` — SessionHandle over HttpAcpTransport

**Files:**
- Create: `crates/buran-tui/src/session_actor.rs`
- Test: `crates/buran-tui/tests/session_actor.rs`

**Interfaces:**
- Consumes: `HttpAcpTransport` (Task 2), `ClientEvent`, `PermissionQuestion` from `acp_client.rs` (reuse the existing event-mapping logic; extract shared mapping into a function both `AcpClient` and the actor call — do not fork the semantics).
- Produces:
```rust
pub struct SessionHandle { /* join handle + command tx */ }
pub enum SessionCommand {
    Prompt(String),
    AnswerPermission(agent_client_protocol::v1::schema::... /* same variant AcpClient uses today */),
    Cancel,
    Kill,
}
pub enum ActorEvent {
    Ready { session_id: String },
    Client(ClientEvent),          // existing enum, unchanged
    Failed(String),               // terminal; actor stops
}
impl SessionHandle {
    pub async fn start(transport: Arc<HttpAcpTransport>, cwd: PathBuf,
                       initial_prompt: Option<String>,
                       events: mpsc::Sender<ActorEvent>) -> anyhow::Result<Self>;
    pub fn send(&self, cmd: SessionCommand);
}
```
Initial prompt ordering (Review Focus #5): the actor sends `initialize` → `session/new { cwd }` → emits `Ready` → **only then** `prompt(initial_prompt)`. Never buffer prompts before Ready.

- [ ] **Step 1: Failing tests** in `tests/session_actor.rs` against a fake in-process HTTP hub (a tokio task that speaks the Task 1-verified wire format — hand-written frames via `tokio::net::TcpListener`, NOT a real `serve`; assert): (a) Ready arrives with the hub-echoed session id; (b) initial prompt is sent strictly after session/new's response (record request order in the fake); (c) background `ClientEvent::Text` flows to the events channel; (d) permission question surfaces as `ClientEvent::Question` and `AnswerPermission` resolves it; (e) transport drop → exactly one `ActorEvent::Failed`, then the actor task ends (no spin: Review Focus #3).
- [ ] **Step 2: Run** — FAIL.
- [ ] **Step 3: Implement** the actor: own task, command mpsc, one notification subscription; map notifications → `ClientEvent` via the shared extractor from `acp_client.rs`; terminal error → single `Failed` + return.
- [ ] **Step 4: Run** — PASS; `cargo clippy -- -D warnings`.
- [ ] **Step 5: Commit** — `feat(tui): session actor over HTTP transport`.

---

### Task 4: `hub.rs` — TUI-owned hub process

**Files:**
- Create: `crates/buran-tui/src/hub.rs`
- Test: `crates/buran-tui/tests/hub.rs`

**Interfaces:**
- Produces:
```rust
pub struct HubProcess { /* child + addr */ }
impl HubProcess {
    /// Spawns `buran serve --listen 127.0.0.1:<port>` (free port probed
    /// via TcpListener::bind("127.0.0.1:0") then dropped), polls /health
    /// until ready (timeout 30s, mirroring HANDSHAKE_TIMEOUT).
    pub async fn spawn(agent_command: &str) -> anyhow::Result<Self>;
    pub fn base_url(&self) -> String; // "http://127.0.0.1:PORT"
}
impl Drop for HubProcess { /* kill child; also reap on Drop to avoid zombies */ }
```
- Consumes: `serve_args`-style flag building; the user's `--agent` string (default `"buran serve"`) — insert `--listen` by string appention consistent with `AcpAgent::from_str` handling in `acp_client.rs` (if the SDK path cannot append flags for a raw child spawn, split the agent string with the same shell-split rule and push `--listen` before spawning).

- [ ] **Step 1: Failing tests**: (a) spawn against a fake agent command that is a tiny script echoing readiness — or, cheaper, spawn the real `buran` binary from the workspace target dir if present, else `#[ignore]`; assert `base_url()` health-checks; (b) dropping `HubProcess` kills the child (assert the child pid is gone after drop).
- [ ] **Step 2: Run** — FAIL. **Step 3: Implement.** **Step 4: Run** — PASS, clippy. **Step 5: Commit** — `feat(tui): TUI-owned hub process`.

---

### Task 5: `manager.rs` — SessionManager: statuses, new/kill/rename

**Files:**
- Create: `crates/buran-tui/src/manager.rs`
- Test: `crates/buran-tui/tests/manager.rs`

**Interfaces:**
- Consumes: `HubProcess`, `HttpAcpTransport`, `SessionHandle`/`ActorEvent`/`SessionCommand`.
- Produces:
```rust
pub enum SessionStatus { Starting, Idle, Streaming, AwaitingPermission, TurnDone, Error(String), Dead }
pub struct SessionEntry {
    pub id: Option<String>,       // None until Ready
    pub title: Option<String>,    // session_title rule via buran-core, until renamed
    pub cwd: PathBuf,
    pub status: SessionStatus,
}
pub struct SessionManager { /* entries, handles, focused, renames */ }
impl SessionManager {
    pub async fn new(hub: HubProcess) -> Self;
    pub async fn start_session(&mut self, cwd: PathBuf, initial_prompt: Option<String>) -> anyhow::Result<()>;
    pub async fn kill(&mut self, index: usize);
    pub fn rename(&mut self, index: usize, title: String);
    pub fn focused(&self) -> Option<usize>;
    pub fn set_focused(&mut self, index: Option<usize>);
    /// Drives one ActorEvent into state. TurnDone set on turn end for
    /// background sessions; cleared by set_focused. Dead on Failed.
    pub async fn poll_event(&mut self) -> Option<(usize, ActorEvent)>;
    pub fn entries(&self) -> &[SessionEntry];
    pub fn groups_by_project(&self) -> Vec<(PathBuf, Vec<usize>)>; // Overview grouping
    pub async fn shutdown(self); // kill all + hub
}
```

- [ ] **Step 1: Failing tests** against two fake in-process hub connections (Task 3's fake): (a) background session reaching turn-end → its status `TurnDone`, focused one stays `Idle`; (b) `kill` removes the entry and the actor task ends; (c) `rename` overrides the title; (d) `Failed` → `Error(String)`, exactly once; (e) `new cwd` rejection from the hub → `Error` row containing the server text (Review Focus #4); (f) `groups_by_project` sorts and groups by cwd.
- [ ] **Step 2: Run** — FAIL. **Step 3: Implement.** **Step 4: Run** — PASS, clippy, fmt. **Step 5: Commit** — `feat(tui): session manager with statuses and lifecycle`.

---

### Task 6: Overview screen + render tests

**Files:**
- Modify: `crates/buran-tui/src/ui.rs` (add `OverviewState`, `render_overview`; reuse theme.rs styling and the picker's row rendering conventions)
- Test: `crates/buran-tui/tests/overview_render.rs` (snapshot style of `tests/picker_render.rs` with `TestBackend`)

**Interfaces:**
- Consumes: `SessionManager::groups_by_project`, `SessionEntry`, `SessionStatus` (Task 5); theme.rs.
- Produces:
```rust
pub struct OverviewState { pub cursor: usize, pub collapsed: HashSet<PathBuf>, pub rows: Vec<OverviewRow> }
pub struct OverviewRow { pub kind: RowKind /* Project{cwd,expanded} | Session{index} */, pub label: String, pub badge: Option<&'static str>, pub meta: String }
pub fn layout_overview(entries: &[SessionEntry], groups: &[(PathBuf, Vec<usize>)],
                       collapsed: &HashSet<PathBuf>) -> Vec<OverviewRow>;
pub fn render_overview(f: &mut ratatui::Frame, area: ratatui::Rect, rows: &[OverviewRow],
                       cursor: usize, tab_bar: &TabBar);
```

- [ ] **Step 1: Failing render tests**: grouping (two projects, sorted), badges (⏸/●/✓/!/blank per status), collapsed section hides its session rows but keeps the header, cursor highlight on the right row, empty multi-state renders the "no sessions — press n" hint.
- [ ] **Step 2: Run** — FAIL. **Step 3: Implement.** **Step 4: Run** — PASS. **Step 5: Commit** — `feat(tui): overview screen with project grouping`.

---

### Task 7: Tab bar + multi wiring in the event loop (`--multi`)

**Files:**
- Modify: `crates/buran-tui/src/ui.rs` (`TabBar` render: `F2 Overview │ <sessions…> │ F10 Quit`, status dots, project path right-aligned)
- Modify: `crates/buran-tui/src/main.rs` (CLI flag `--multi`; screen enum `Screen::{Overview, Session}`; the event loop `select!` gains the manager's event poll; keymap: `F2`/`Esc` to Overview, `Alt-1..9` jump, Overview keys `n`/`r`/`k`/`d`/`Del`/`Enter`/arrows/space-collapse)
- Test: `crates/buran-tui/tests/tabbar_render.rs`; behavior tests in `tests/multi_flow.rs`

**Interfaces:**
- Consumes: Tasks 4–6. Produces: working `buran-tui --multi` end-to-end against a real hub (integration test).
- Permission policy (Review Focus #2): the event loop tracks `modal_open: Option<usize>` (session index). A `Question` from a non-focused session never opens a modal — it only sets the badge. When the user focuses a session with a pending question, the modal opens then. Only one modal at a time.

- [ ] **Step 1: Failing tabbar render tests** (dots per status, truncation with many sessions, active-tab highlight).
- [ ] **Step 2: Failing multi_flow integration tests** (real `buran serve --listen` from the workspace build, `#[ignore]`-gated if the binary path is unavailable): start two sessions, background one streams text while Overview is shown (assert buffered transcript grows), permission in background → badge not modal; focus it → modal opens; answer → turn completes.
- [ ] **Step 3: Implement** flag, screen switch, keymap, modal gating. **Step 4: Run all buran-tui tests** — PASS; clippy; fmt. **Step 5: Commit** — `feat(tui): multi-session mode (--multi): tab bar, overview, keymap`.

---

### Task 8: New-session overlay (project + initial prompt)

**Files:**
- Modify: `crates/buran-tui/src/ui.rs` (overlay widget; reuse the permission-modal overlay conventions — opaque overlay per commit a9a7e2e)
- Modify: `crates/buran-tui/src/main.rs` (`n` handling: overlay state, field focus, submit → `manager.start_session`)
- Test: `crates/buran-tui/tests/new_session_overlay.rs`

**Interfaces:**
- Consumes: Task 5 `start_session`; Task 7 keymap plumbing. Produces: `n` → overlay (project path input defaulting to TUI cwd, initial-prompt input optional, Tab switches fields, Enter submits, Esc cancels) → session starts → stays on Overview.
- [ ] **Step 1: Failing render tests** (defaults prefilled, focus ring on active field, submit calls `start_session` with the entered cwd+prompt — assert via a `SessionManager` test double).
- [ ] **Step 2: Run** — FAIL. **Step 3: Implement.** **Step 4: Run** — PASS, full test suite, clippy, fmt. **Step 5: Commit** — `feat(tui): new-session overlay with project and initial prompt`.

---

### Task 9: Kill/rename confirm + final integration pass

**Files:**
- Modify: `crates/buran-tui/src/ui.rs` (confirm modal for kill — reuse permission-modal machinery; inline rename input)
- Modify: `crates/buran-tui/src/main.rs` (keymap for `k`→confirm, `r`→input)
- Test: extend `tests/overview_render.rs`, `tests/multi_flow.rs`

- [ ] **Step 1: Failing tests**: kill shows confirm; confirm sends `Kill` and the row disappears; `Esc` on confirm cancels; rename input commits with Enter.
- [ ] **Step 2: Run** — FAIL. **Step 3: Implement.** **Step 4: Full gate**: `cargo test -p buran-tui && cargo clippy --workspace -- -D warnings && cargo fmt --check`. Also run the `#[ignore]`d integration tests if the hub binary is built: `cargo test -p buran-tui -- --ignored`. **Step 5: Commit** — `feat(tui): kill confirm and inline rename`.

---

### Task 10: Docs

**Files:**
- Modify: `README.md` (multi-session section: `buran-tui --multi`, keymap table, hub lifecycle note)
- Modify: `docs/adr/0015-tui-multi-session-hub.md` — append "Implemented: <date>, PR/branch" when merged.

- [ ] **Step 1: Write docs. Step 2: `cargo fmt --check`. Step 3: Commit** — `docs: multi-session TUI usage`.

## Plan self-review notes

- Spec coverage: hub lifecycle (T4), transport+spike (T1–2), actor/background liveness (T3), statuses/badges/projects (T5–6), UI+keymap+tab bar (T6–7), permissions single-modal (T7), new+initial prompt (T8), kill/rename (T9), non-goals honored (no reconnect/split/broadcast/persisted renames anywhere).
- Type consistency checked: `SessionStatus`, `ActorEvent`, `SessionCommand`, `start_session(cwd, Option<String>)` used identically across tasks.
