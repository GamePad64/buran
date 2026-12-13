# Native `load_skill` Tool Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the `<skill>Name</skill>` tag convention with a native tool registry inside `AgentLoop`; `load_skill` is its first tool. The TUI renders skill loads as `skill > Loading skill: <name>` with the name in cyan bold.

**Architecture:** A `NativeTool` trait on `AgentLoop` (bare tool names, dispatched before the MCP `server/tool` map). `load_skill` closes over the scanned skill registry. MCP stays the external-tool channel; no code branch about ACT anywhere.

**Tech Stack:** existing crates only (tokio, serde_json, rmcp untouched, hclient untouched).

**Spec:** `docs/superpowers/specs/2026-12-13-native-skill-tool-design.md`

## Global Constraints

- `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --check` pass at every task boundary.
- Tests: unit tests for registry dispatch and `load_skill` behavior; LLM-loop tests via the existing mock LLM seam (same pattern as existing `loop_` tests); TUI render test on `TestBackend`. No real HTTP servers.
- American English; conventional commits.
- `/tools` and `/skills` introspection commands must reflect the new mechanism.
- The `<skill>` tag handler is removed from the loop; stored transcripts containing the tag stay verbatim (no replay-time injection).

## Review Focus

- **Dispatch collision**: native tools use bare names (`load_skill`), MCP wire names are `server__tool` — a native name can never collide. Pinned by a registry dispatch test with both registered.
- **Auto-allow read-only**: `load_skill` must NOT trigger a permission prompt in `ask` mode. Pinned by a loop test asserting no `PermissionQuery` event for it.
- **Unknown skill degrades to model-visible error**, not loop error. Pinned by unit test.
- **Tag removal completeness**: no code path may still inject a skill body on `<skill>` text (grep `skill_continuation` must come up empty). Pinned by Task 3's test.

---

### Task 1: Native tool registry on `AgentLoop`

**Files:**
- Modify: `crates/buran/src/llm/loop_.rs` (trait, registry field, `with_native_tool`, dispatch in the tool-execution block before `tool_map` lookup)

**Steps:**
- [ ] Define `pub trait NativeTool` (`name`, `description`, `parameters`, `async call -> Result<ToolOutput, McpError>`) in `loop_.rs` (or a sibling `native.rs` re-exported from `llm`).
- [ ] Add `native_tools: Vec<Arc<dyn NativeTool>>` + `with_native_tool` builder; merge their `ToolDef`s into `tool_defs` inside `with_catalog` (or a shared rebuild fn so ordering is deterministic: native first, then MCP).
- [ ] In the execution block (`loop_.rs:~585`), resolve `call.function.name` against the native registry first (bare name), else fall back to `tool_map` (`server/tool` -> `call_streaming`).
- [ ] Tests (same file `tests` module or existing loop test file): (a) native tool dispatches and returns output; (b) MCP name still routes to the mock manager; (c) native+MCP registered together -> no collision, both callable.

### Task 2: `load_skill` native tool + prompt change

**Files:**
- New: `crates/buran/src/skills/tool.rs` (the `load_skill` tool impl; re-export from `skills/mod.rs`)
- Modify: `crates/buran/src/acp/server.rs` — `build_system_prompt` (`~:1435`): instruction becomes "To load a skill, call the `load_skill` tool."; register the tool on `AgentLoop` where `.with_skills` is called today (`server.rs:~1190`) when the scan is non-empty; update `run_tools_command` text (`~:667`)
- Test: `crates/buran/src/skills/tool.rs` unit tests or `crates/buran/tests/`

**Steps:**
- [ ] Implement `LoadSkillTool { skills: Vec<SkillDescription> }`: `parameters` = JSON Schema `{"name": "string"}`; `call` finds by name, `crate::skills::load_body`, returns markdown text; unknown/IO error -> `ToolOutput { is_error: true }` text (never panic).
- [ ] Register it in the ACP server session construction when `!skills.is_empty()`; mark it read-only in `read_only_tools` so diff-watch skips and permission auto-allows.
- [ ] Update `build_system_prompt` skill section wording; update `/tools` built-in line to `load_skill — load a skill body into context (see /skills)`.
- [ ] Tests: (a) known name returns body markdown; (b) unknown name -> `is_error`; (c) prompt contains "call the `load_skill` tool" and skill descriptions.

### Task 3: Remove the `<skill>` tag convention

**Files:**
- Modify: `crates/buran/src/llm/loop_.rs` — delete `skill_continuation`, `first_assistant_message`, the `requested.is_empty()` tag branch (`~:481`), `with_skills`, `skills` field
- Modify: `crates/buran/src/acp/server.rs` — drop `.with_skills(...)` call (tool registration replaces it)
- Modify: `docs/adr/0004-skills.md` — amendment section: loading superseded by native `load_skill`
- Test: existing loop tests referencing the tag are rewritten/removed; new test: assistant text starting with `<skill>...` ends the turn with no injection

**Steps:**
- [ ] Remove the tag machinery; keep `skills::scan` results only feeding the tool registration.
- [ ] `grep -rn "skill_continuation\|with_skills" crates/` -> empty.
- [ ] Update `docs/adr/0004-skills.md` with the amendment.
- [ ] Test: first assistant message `<skill>Foo</skill>` -> `TurnDone`, transcript keeps the text, no system continuation message.

### Task 4: TUI render — `skill > Loading skill: <name>`

**Files:**
- Modify: `crates/buran-tui/src/ui.rs` — `transcript_lines` (`Entry::ToolCall` arm, `~:976`)
- Test: `crates/buran-tui/tests/transcript_render.rs`

**Steps:**
- [ ] When the tool call's title/name is `load_skill`, render one line: prefix `skill > ` styled like other prefixes, `Loading skill: ` plain, then the skill name extracted from args in `Color::Cyan` + `Modifier::BOLD`. Finish state keeps the existing suffix style.
- [ ] Any other tool name renders exactly as today.
- [ ] Test: entry with `load_skill` args `{"name":"using-superpowers"}` -> buffer contains a cyan-bold span `using-superpowers` and the line starts `skill > Loading skill:`; regression: `shell__run_command` renders as before.

### Task 5: End-to-end loop test

**Files:**
- Test: `crates/buran/tests/` (extend an existing loop/acp test file following the mock-LLM pattern)

**Steps:**
- [ ] Mock LLM streams: round 1 -> tool call `load_skill {"name":"demo"}`; round 2 -> final text. Skill registry has `demo` with a known body. Assert: `ToolCallStarted` with `load_skill`, no `PermissionQuery`, second round's request history contains the tool result carrying the body, turn ends with the final text.
- [ ] `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --check` green.

---

Task 5 done -> commit any remaining sweep, report. Total: 5 tasks, each independently committable (`feat(llm):` 1-3 grouped as makes sense, `feat(tui):` 4, `test:` 5).
