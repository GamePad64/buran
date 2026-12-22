# Hub-as-Subagent-Service Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Move subagent delegation into buran-hub as an in-process MCP-over-stdio facade (`spawn`/`send`/`wait`/`list`), delete the ADR 0011 process model from the monolith, keep `buran subagents` as a thin status CLI.

**Architecture:** The hub already owns registry (Live/Dead), session mux (turn lock, `-32000` busy, pumps), transcript resurrection, and agent spawning (`agent.rs`). A new `crates/buran-hub/src/subagents_mcp.rs` is a plain MCP-over-stdio server that calls those internals directly; it is launched as the agent session's MCP child (`buran subagents --serve`, registered in `.mcp.json`) and attaches to the hub socket, presenting its caller's hub session id. Spawned subagents are ordinary hub sessions.

**Tech Stack:** rmcp (MCP server), tokio, existing hub internals (`RegistryHandle`, `SessionMux`, `spawn_process_with`), hclient-mock for LLM in tests, nextest.

**Spec:** `docs/superpowers/specs/2026-12-22-hub-subagents-design.md` (ADR 0019 accepted)

## Global Constraints

- MSRV policy: latest stable; `rust-toolchain.toml` with `channel = "stable"`, no version pins.
- `cargo clippy -- -D warnings` and `cargo fmt --check` must pass.
- Tests run under `cargo nextest run` (project convention).
- American English everywhere; conventional commits.
- No new HTTP stacks; no hand-rolled SSE; no per-provider logic.
- `[subagents]` config section in `buran-core/src/config.rs` stays unchanged (`enabled` default false, `max_children`, `timeout_secs`, `model`).
- The harness (`buran-core` agent loop, ACP layer) gains zero subagent branches — the facade is config-registered like any MCP server.
- Logs to stderr/file only; the facade's stdout is its MCP channel.

## Review Focus

1. **Caller identity spoofing:** any local process can connect to the hub socket and claim a session id. Expect: the hub validates the claim against the registry (session must be Live, `spawn` calls from sessions already recorded as children are rejected on depth). Test in Task 1.
2. **Cap bypass via spawn races:** concurrent `spawn` calls must not exceed `max_children` live children — the cap check and the registry upsert must be atomic from the caller's view (registry len checked under the same await-free section, or a dedicated mutex). Test in Task 2.
3. **`wait` resolving early/empty:** a turn's final text must not be read before the completion marker (the 300 ms funnel hold exists for chunk ordering — `wait` must consume the marker, not the last chunk it happens to see). Test in Task 4.
4. **Dead-child `wait`:** must return the transcript's final assistant text, not an error, and must not hang when no transcript exists. Test in Task 4.
5. **Facade stdout discipline:** any tracing/log line to stdout corrupts the MCP channel and the model sees garbage. Test in Task 3 (stderr-only logging assertion).

---

### Task 1: Facade skeleton — attach handshake, caller identity, `list`

**Files:**
- Create: `crates/buran-hub/src/subagents_mcp.rs`
- Modify: `crates/buran-hub/src/lib.rs` (module declaration, `pub mod subagents_mcp;`)
- Modify: `crates/buran-hub/src/server.rs` (accept facade attach requests on the hub dialect: `_buran/subagentsAttach`)
- Test: `crates/buran-hub/tests/subagents_facade.rs`

**Interfaces:**
- Consumes: `RegistryHandle::{get, list, upsert}` (`crates/buran-hub/src/registry.rs`), `SessionEntry { id, store_id, cwd, agent_bin, state }`, `SessionState::{Live, Dead}`.
- Produces: `pub struct SubagentsFacade` with `pub async fn attach(hub: HubEndpoints, claimed_session: String) -> Result<SubagentsFacade, FacadeError>`; `pub async fn list(&self) -> Vec<SessionEntry>`; `HubEndpoints { registry: RegistryHandle, mux: SessionMux, config: buran_core::config::Config }` (new struct aggregating what the facade needs; later tasks add methods to it via the facade).

- [ ] **Step 1: Write the failing test** — attach validation. Model it on the existing hub e2e fixtures (`crates/buran-hub/tests/e2e.rs` spawns the hub server in-process; reuse that harness):

```rust
// crates/buran-hub/tests/subagents_facade.rs
mod common; // reuse e2e.rs's in-process hub fixture module if extracted; otherwise copy its setup

#[tokio::test]
async fn attach_rejects_unknown_session() {
    let hub = common::hub().await; // in-process hub with empty registry
    let err = SubagentsFacade::attach(hub.endpoints(), "no-such-id".into())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unknown session"));
}

#[tokio::test]
async fn attach_rejects_dead_session() {
    let hub = common::hub().await;
    hub.registry.upsert(SessionEntry { id: "s1".into(), store_id: None, cwd: ".".into(), agent_bin: "buran".into(), state: SessionState::Dead }).await;
    assert!(SubagentsFacade::attach(hub.endpoints(), "s1".into()).await.is_err());
}

#[tokio::test]
async fn list_mirrors_registry() {
    let hub = common::hub().await;
    hub.registry.upsert(entry("s1", SessionState::Live)).await;
    let facade = SubagentsFacade::attach(hub.endpoints(), "s1".into()).await.unwrap();
    let ids: Vec<_> = facade.list().await.into_iter().map(|e| e.id).collect();
    assert_eq!(ids, vec!["s1".to_string()]);
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo nextest run -p buran-hub subagents_facade`
Expected: FAIL — `subagents_mcp` module / `SubagentsFacade` does not exist.

- [ ] **Step 3: Implement** — `subagents_mcp.rs`:

```rust
//! Hub-side subagent delegation facade (ADR 0019, accepted 2026-12-22).
//! A plain MCP-over-stdio server from the agent session's perspective
//! (registered in .mcp.json); in-process it is the hub's own code
//! calling RegistryHandle/SessionMux directly. Caller identity: the
//! agent process passes its hub session id down one hop (BURAN_SESSION_ID,
//! minted by the agent at spawn time); the hub validates the claim
//! structurally against the registry — the env var is a claim, not the
//! authority. This removes ADR 0011's sharp edge (env writes crossing
//! processes): the hub-side validation is the only trust root.

pub struct HubEndpoints {
    pub registry: crate::registry::RegistryHandle,
    pub mux: crate::session_mux::SessionMux,
    pub config: buran_core::config::Config,
}

#[derive(Debug, thiserror::Error)]
pub enum FacadeError {
    #[error("unknown session: {0}")]
    UnknownSession(String),
    #[error("session {0} is not live")]
    NotLive(String),
    #[error("subagents disabled in config")]
    Disabled,
}

pub struct SubagentsFacade {
    endpoints: HubEndpoints,
    caller: String,
}

impl SubagentsFacade {
    pub async fn attach(endpoints: HubEndpoints, claimed_session: String) -> Result<Self, FacadeError> {
        if !endpoints.config.subagents.enabled {
            return Err(FacadeError::Disabled);
        }
        let entry = endpoints
            .registry
            .get(&claimed_session)
            .await
            .ok_or_else(|| FacadeError::UnknownSession(claimed_session.clone()))?;
        if entry.state != SessionState::Live {
            return Err(FacadeError::NotLive(claimed_session));
        }
        Ok(Self { endpoints, caller: claimed_session })
    }

    pub async fn list(&self) -> Vec<crate::registry::SessionEntry> {
        self.endpoints.registry.list().await
    }
}
```

Also implement the rmcp `ServerHandler` for `SubagentsFacade` exposing only `list` for now (tool schema: no parameters, returns JSON array of `{id, state, cwd}`), and add the `_buran/subagentsAttach` dialect route in `server.rs` that constructs `HubEndpoints` from `HubState` and performs `attach` — this is how the stdio child authenticates. Keep all logging on `tracing` (stderr).

- [ ] **Step 4: Run to verify pass**

Run: `cargo nextest run -p buran-hub subagents_facade`
Expected: PASS (3 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/buran-hub/src/subagents_mcp.rs crates/buran-hub/src/lib.rs crates/buran-hub/src/server.rs crates/buran-hub/tests/subagents_facade.rs
git commit -m "feat(hub): subagents facade skeleton — attach handshake, caller validation, list"
```

---

### Task 2: `spawn` — child as hub session, depth check, cap

**Files:**
- Modify: `crates/buran-hub/src/subagents_mcp.rs`
- Modify: `crates/buran-hub/src/server.rs` (extract the spawn tail of the `session/new` handler into a reusable `pub async fn spawn_session(endpoints, caller: Option<&str>, cwd, model) -> Result<String, String>` in `subagents_mcp.rs` or `agent.rs`; the handler calls it)
- Test: `crates/buran-hub/tests/subagents_facade.rs`

**Interfaces:**
- Consumes: `crate::agent::spawn_process_with(&SessionEntry, Arc<Delegator>, bundled_fs_fallback, mux, ...)` (signature as called in `server.rs` `session/new` handler), `RegistryHandle::{upsert, list, get}`, `SessionEntry`.
- Produces: `impl SubagentsFacade { pub async fn spawn(&self, prompt: String, cwd: Option<String>, model: Option<String>) -> Result<String, String> }` — returns the new hub session id; `pub fn is_descendant(entry: &SessionEntry, caller: &str) -> bool` helper reading the `subagent_of` marker (see below).

- [ ] **Step 1: Write failing tests**

```rust
#[tokio::test]
async fn spawn_creates_live_session_and_returns_id() {
    let hub = common::hub().await; // fixture with a mock agent binary, as e2e.rs does
    let facade = SubagentsFacade::attach(hub.endpoints(), "parent".into()).await.unwrap();
    let id = facade.spawn("do a thing".into(), None, None).await.unwrap();
    let e = hub.registry.get(&id).await.unwrap();
    assert_eq!(e.state, SessionState::Live);
}

#[tokio::test]
async fn spawn_from_child_rejected_depth() {
    let hub = common::hub().await;
    hub.registry.upsert(entry_marked("child", SessionState::Live, "parent")).await;
    let facade = SubagentsFacade::attach(hub.endpoints(), "child".into()).await.unwrap();
    let err = facade.spawn("x".into(), None, None).await.unwrap_err();
    assert!(err.contains("depth"), "got: {err}");
}

#[tokio::test]
async fn spawn_enforces_max_children() {
    let hub = common::hub_with_config(|c| c.subagents.max_children = 1).await;
    let facade = SubagentsFacade::attach(hub.endpoints(), "parent".into()).await.unwrap();
    facade.spawn("a".into(), None, None).await.unwrap();
    // The first child is Live and counts; second spawn hits the cap.
    let err = facade.spawn("b".into(), None, None).await.unwrap_err();
    assert!(err.contains("max_children"), "got: {err}");
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo nextest run -p buran-hub subagents_facade`
Expected: FAIL — no `spawn` method.

- [ ] **Step 3: Implement**

- `SessionEntry` gains a `subagent_of: Option<String>` field (this is also the transcript head marker the spec fixes — the hub writes it into the child's transcript head at spawn; the registry is the runtime authority). Update all construction sites (`server.rs` session/new, catalog restore) with `subagent_of: None` except spawn.
- `spawn`: under a dedicated `tokio::sync::Mutex` in the facade (cap-atomicity, Review Focus #2): check depth (`caller`'s entry has `subagent_of.is_some()` → reject), count Live entries with `subagent_of.is_some()` against `config.subagents.max_children`, then mint the session id, upsert the entry (`subagent_of: Some(caller)`), call `spawn_process_with` mirroring the `session/new` tail, and issue the initial prompt through `mux.prompt_turn(&id, vec![ContentBlock::text(prompt)])` — the oneshot receiver is dropped intentionally (fire-and-forget; `wait` subscribes to the pump). Return the id.
- The `model` parameter maps to the child's provider override only if `config.subagents.model` is None; keep it a pass-through string into the child's env-free config path used by `session/new` today (if `session/new` has no model plumbing, accept the parameter but return a clear "model override not supported in v1" error — honest limitation, no silent drop).

- [ ] **Step 4: Run to verify pass**, then commit:

```bash
git add -A crates/buran-hub
git commit -m "feat(hub): subagents spawn — children as hub sessions, depth<=2, max_children cap"
```

---

### Task 3: `send` — prompt into a live session, busy as backpressure

**Files:**
- Modify: `crates/buran-hub/src/subagents_mcp.rs`
- Test: `crates/buran-hub/tests/subagents_facade.rs`

**Interfaces:**
- Consumes: `SessionMux::prompt_turn(&self, session_id, blocks) -> Result<oneshot::Receiver<Result<PromptResponse, String>>, MuxError>`; `MuxError::Busy`, `MuxError::UnknownSession`.
- Produces: `pub async fn send(&self, session_id: String, prompt: String) -> Result<(), String>`.

- [ ] **Step 1: Failing test** — send to the caller's own session must be rejected (self/deadlock guard belongs to `send` too, per spec):

```rust
#[tokio::test]
async fn send_to_self_rejected() {
    let hub = common::hub().await;
    let facade = SubagentsFacade::attach(hub.endpoints(), "parent".into()).await.unwrap();
    let err = facade.send("parent".into(), "hi".into()).await.unwrap_err();
    assert!(err.contains("own session"), "got: {err}");
}

#[tokio::test]
async fn send_unknown_session_is_clear_error() {
    let hub = common::hub().await;
    let facade = SubagentsFacade::attach(hub.endpoints(), "parent".into()).await.unwrap();
    let err = facade.send("ghost".into(), "hi".into()).await.unwrap_err();
    assert!(err.contains("unknown session"), "got: {err}");
}
```

- [ ] **Step 2: Verify failure**, then implement:

```rust
pub async fn send(&self, session_id: String, prompt: String) -> Result<(), String> {
    if session_id == self.caller {
        return Err(format!("refusing to send to the caller's own session ({session_id}); that would deadlock on your own turn"));
    }
    let entry = self.endpoints.registry.get(&session_id).await
        .ok_or_else(|| format!("unknown session: {session_id}"))?;
    if entry.state != SessionState::Live {
        return Err(format!("session {session_id} is not live ({:?})", entry.state));
    }
    match self.endpoints.mux.prompt_turn(&session_id, vec![ContentBlock::text(prompt)]).await {
        Ok(_rx) => Ok(()), // fire-and-forget like spawn; wait() observes completion
        Err(MuxError::Busy) => Err(format!("session {session_id} is mid-turn; retry later (busy is the backpressure signal)")),
        Err(e) => Err(e.to_string()),
    }
}
```

- [ ] **Step 3: Verify pass.** Commit:

```bash
git commit -am "feat(hub): subagents send — prompt into live session, busy backpressure, self-guard"
```

---

### Task 4: `wait` — pump subscription to turn marker; Dead → transcript

**Files:**
- Modify: `crates/buran-hub/src/subagents_mcp.rs`
- Modify: `crates/buran-hub/src/session_mux.rs` (expose the turn-completion marker on the subscriber stream if it is not already distinguishable — `prompt_turn` already funnels completion; if updates lack a marker, add `is_turn_end: bool` to the yielded update payload internally; do not change wire format)
- Test: `crates/buran-hub/tests/subagents_facade.rs`

**Interfaces:**
- Consumes: `SessionMux::subscribe_updates` / pump streams (whatever `e2e.rs` uses to observe `session/update` text), transcript store final-text extraction (reuse the resurrection path's reader — find it in `crates/buran-core/src/store/replay.rs`).
- Produces: `pub async fn wait(&self, session_id: String, timeout_secs: Option<u64>) -> Result<String, String>` — the final assistant text.

- [ ] **Step 1: Failing tests**

```rust
#[tokio::test]
async fn wait_returns_final_text_after_turn() {
    let hub = common::hub_with_mock_llm().await; // mock agent that streams a fixed final text
    let facade = SubagentsFacade::attach(hub.endpoints(), "parent".into()).await.unwrap();
    let id = facade.spawn("say the word".into(), None, None).await.unwrap();
    let text = facade.wait(id, Some(10)).await.unwrap();
    assert_eq!(text, "the word");
}

#[tokio::test]
async fn wait_on_dead_child_reads_transcript() {
    let hub = common::hub().await;
    hub.seed_transcript_final_text("dead-child", "done long ago"); // fixture writes a minimal transcript
    hub.registry.upsert(entry_marked("dead-child", SessionState::Dead, "parent")).await;
    let facade = SubagentsFacade::attach(hub.endpoints(), "parent".into()).await.unwrap();
    assert_eq!(facade.wait("dead-child".into(), None).await.unwrap(), "done long ago");
}

#[tokio::test]
async fn wait_on_ancestor_rejected() {
    let hub = common::hub().await;
    hub.registry.upsert(entry_marked("child", SessionState::Live, "parent")).await;
    let facade = SubagentsFacade::attach(hub.endpoints(), "child".into()).await.unwrap();
    let err = facade.wait("parent".into(), None).await.unwrap_err();
    assert!(err.contains("ancestor") || err.contains("own session"), "got: {err}");
}

#[tokio::test]
async fn wait_dead_without_transcript_errors_honestly() {
    let hub = common::hub().await;
    hub.registry.upsert(entry_marked("gone", SessionState::Dead, "parent")).await;
    let facade = SubagentsFacade::attach(hub.endpoints(), "parent".into()).await.unwrap();
    assert!(facade.wait("gone".into(), None).await.unwrap_err().contains("no transcript"));
}
```

- [ ] **Step 2: Verify failure.** Implement:
  - `wait` guards first: `session_id == caller` or `entry.subagent_of == Some(caller-chain ancestor)` → reject with the ancestor error (the registry gives parent→child edges; walk `subagent_of` up from the caller to reject its ancestors — depth ≤ 2 makes this a one-step walk).
  - Live: subscribe to the session pump, await the turn-end marker (Review Focus #3), extract the final assistant text from the accumulated updates, apply `timeout_secs` (default `config.subagents.timeout_secs`) with a `tokio::time::timeout` that errors `"wait timed out after {n}s; the session is still running"`.
  - Dead: read the transcript's final assistant message via the store replay reader; missing/unreadable transcript → `Err("session {id} is Dead and no transcript holds a final answer")`.
- [ ] **Step 3: Verify pass.** Commit:

```bash
git commit -am "feat(hub): subagents wait — turn-marker subscription, Dead children resolve from transcripts"
```

---

### Task 5: rmcp tool surface, disabled-withhold, `buran subagents` thin CLI, delete old model

**Files:**
- Modify: `crates/buran-hub/src/subagents_mcp.rs` (full `ServerHandler`: tools `spawn/send/wait/list` with JSON schemas matching the signatures above; a depth-2 facade (caller has `subagent_of.is_some()`) advertises `list` only — `spawn` withheld for an honest tool list)
- Modify: `crates/buran-hub/src/server.rs` (on `_buran/subagentsAttach`, serve the rmcp handler over the connection's stdio plumbing)
- Modify: `crates/buran/src/subagents.rs` → replace with the thin CLI body (delete `spawn_child`, `wait_child`, the ACP-child driver, the store-scan parent-id logic, `AgentState`, the child table)
- Modify: `crates/buran/src/cli.rs:313-318` (keep `Command::Subagents` dispatch; it now calls the new `run`)
- Delete: `crates/buran/tests/subagents_server.rs`
- Modify: `crates/buran/tests/cli_subagents.rs` (rewrite for the status command)
- Test: `crates/buran/tests/cli_subagents.rs`

**Interfaces:**
- Consumes: everything from Tasks 1–4; `crate::state_file::record_path()` / `HubRecord { socket, pid, version, started_at }` (`crates/buran-hub/src/state_file.rs`) for hub liveness.
- Produces: `buran subagents` prints: hub state (running at `<socket>` / not running), whether `[subagents].enabled` is set, the live child list (from the hub's registry via a `_buran/subagentsAttach` + `list` round-trip when possible), and the `.mcp.json` registration snippet when disabled. `buran subagents --serve` runs the stdio MCP facade (this is what `.mcp.json` points at; it reads `BURAN_SESSION_ID`, attaches, and serves rmcp over stdio).

- [ ] **Step 1: Failing CLI test**

```rust
// crates/buran/tests/cli_subagents.rs (rewritten)
#[test]
fn status_reports_missing_hub_and_prints_registration_snippet() {
    // Run in a temp dir with no hub state file and [subagents] enabled = false.
    let out = cli(["subagents"]);
    assert!(out.contains("not running"));
    assert!(out.contains(".mcp.json"));
}
```

- [ ] **Step 2: Verify failure.** Implement the thin CLI: read `state_file::record_path()`, check pid liveness (the same check `buran hub status` does, if it exists — otherwise a `kill(pid, 0)`-equivalent via `std::process` is forbidden; use the socket connect probe the hub state file already documents), print status + snippet:

```toml
# offered snippet when disabled
[subagents]
enabled = true
max_children = 4
timeout_secs = 600
```

```json
{ "buran-subagents": { "command": "buran", "args": ["tool", "subagents", "--serve"] } }
```

  Then delete the old process model (`spawn_child`, `wait_child`, driver tasks, `AgentState`) — the file shrinks to: `--serve` mode (env claim → attach → rmcp serve on stdio) and `run()` status printing. Delete `tests/subagents_server.rs`; port any still-relevant assertions (cap message wording, transcript marker presence) into the hub tests from Tasks 2/4 if not already covered.
- [ ] **Step 3: Verify pass** (`cargo nextest run -p buran -p buran-hub`). Commit:

```bash
git add -A crates/buran crates/buran-hub
git commit -m "feat!: subagents move to the hub — thin buran CLI, ADR 0011 process model deleted"
```

---

### Task 6: Docs, e2e delegation loop, full CI pass

**Files:**
- Modify: `README.md` (subagents section: hub-backed, spawn/send/wait/list, `.mcp.json` snippet)
- Create: `crates/buran-hub/tests/subagents_e2e.rs` (spec's headline e2e: spawn → observe `session/update` stream → `wait` returns final text, with a mock LLM agent; plus the send-to-busy `-32000` surfacing check from Task 3 if not covered)
- Modify: `docs/adr/0011*` add a one-line header note "process model superseded by ADR 0019 (implemented 2026-12-22)"

- [ ] **Step 1: Write the e2e** (mock-agent fixture from `agent.rs` tests + `common::hub_with_mock_llm()`): parent prompts the model; the mock LLM's tool-call loop invokes `spawn` then `wait`; assert the parent's final text quotes the child's final text, and the `buran sessions`-style registry listing shows the child with `subagent_of = parent`.
- [ ] **Step 2: Run** `cargo nextest run -p buran-hub` — PASS.
- [ ] **Step 3: Docs + header notes.** Commit.
- [ ] **Step 4: Full gate:**

```bash
cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings && cargo nextest run
```

Expected: all green. Commit any fallout as `fix: ...`.

---

## Self-review notes

- Spec coverage: attach/caller identity (T1), depth ≤ 2 + cap (T2), send/self-guard (T3), wait marker + Dead transcript + ancestor guard (T4), tool surface + withhold + thin CLI + deletion (T5), e2e + docs (T6). Permission routing is inherited from the hub's existing broadcast machinery (no code change needed — noted here so no task pretends to build it; e2e in T6 exercises a child prompt end-to-end which crosses that path).
- The `model` parameter of `spawn` may be an honest v1 limitation ("not supported") if `session/new` has no model plumbing — Task 2 rules this explicitly rather than leaving it open.
- Type consistency: `HubEndpoints`, `SubagentsFacade::{attach, list, spawn, send, wait}`, `SessionEntry.subagent_of` used identically across tasks.
