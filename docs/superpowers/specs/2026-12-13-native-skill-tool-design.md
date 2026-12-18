# Design: Native `load_skill` tool — replace the `<skill>` tag convention

- Date: 2026-12-13
- Status: approved (design rounds with the owner)
- Related: ADR 0004 (skills), ADR 0002 (permissions), ADR 0005 (bundled server precedent)

## Intent

When the model loads a skill, the user should see a clear line in the TUI
chat: `skill > Loading skill: <name>` with the name in cyan bold. The
current `<skill>Name</skill>` tag convention streams the raw tag as plain
assistant text — there is no structured signal a client can render.

## Decision summary

Replace the tag convention with a **native tool registry** inside the
agent loop; `load_skill` is its first tool. MCP stays the channel for
external tools; ACT stays the recommended default tool layer (no code
branch about ACT anywhere).

## Approaches considered

1. **TUI-side text sniffing** — buffer the first assistant message in the
   TUI, detect the tag, render specially. Rejected: fragile across chunk
   boundaries; every client would reimplement it.
2. **Bundled MCP server (in-process rmcp pair)** — precedent exists
   (ADR 0005 fs fallback). Rejected for this case: full JSON-RPC plumbing
   in memory for one tool; native registration is ~80 lines instead of
   ~300.
3. **Client-provided tools via ACP extension** — rejected: tools would
   vanish under non-buran clients (Zed); agent must be self-sufficient.
4. **Skill registry as an ACT component** — rejected by the owner after
   discussion: violates "no code branch about ACT", splits the source of
   truth (buran scans/injects, ACT would fetch), and breaks skills on a
   machine without ACT.
5. **Native tool registry (chosen)**.

## Design

### Native tool registry (crates/buran)

```rust
#[async_trait]
pub trait NativeTool: Send + Sync {
    fn name(&self) -> &str;                     // "load_skill"
    fn description(&self) -> &str;
    fn parameters(&self) -> serde_json::Value;  // JSON Schema
    async fn call(&self, args: serde_json::Value) -> Result<ToolOutput, ToolError>;
}
```

- `AgentLoop` merges native tools and MCP tools into one `tool_defs`
  list — the model sees no difference. Dispatch by name: bare names go
  to the registry, `server.tool` goes to MCP.
- `load_skill` closes over the scanned skill registry; `call` finds the
  skill, loads the body, returns the markdown. Unknown name -> JSON-RPC
  style error result (no panic).
- Registration is config-driven: at least one skill found -> tool
  registered; none -> the tool does not exist (no empty tool in the
  system prompt).
- Permissions: native tools flow through the existing
  `PermissionQuery`/policy path; `load_skill` is read-only -> auto-allow
  by the default policy.

### Prompt change

Skill descriptions stay in the system prompt as today; the instruction
changes from "emit `<skill>Name</skill>`" to "call `load_skill` with the
name". Bodies still load lazily, on demand — the property the tag
convention existed to protect.

### Tag convention removal

`skill_continuation` in `loop_.rs` and the `first_assistant_message`
detection are removed. ADR 0004 gets an amendment (superseded loading
section): the tag text in old stored transcripts is kept verbatim in
history, only the loop-side handler goes away. (Note: session resume of
a tag emitted mid-stream is out of scope; tags only ever appeared at
turn starts.)

### TUI rendering (crates/buran-tui)

- Tool calls whose tool name is `load_skill` render as
  `skill > Loading skill: <name>`, name in cyan bold, matching the
  existing `you >` / `tool >` prefix styles. Recognition is by the
  registered tool name (from args `name` field), not a hardcoded
  "skills" string.
- No other TUI changes; `ToolCallStarted/Finished` already flow through
  `session/update`.

### Non-goals

- Skills as slash commands (`available_commands_update`) — possible
  follow-up, separate ticket.
- Native fs fallback via the same registry — candidate follow-up, ADR
  0005 stays as-is for now.
- Remote skills-over-MCP sources — unchanged (they add descriptions to
  the registry; loading a remote body may later be a native tool that
  proxies over MCP, out of scope here).

## Open items

- Dispatch keys: MCP tools keep the `server.tool` qualified form
  (current behavior); native tools use bare names, which cannot collide
  with qualified ones.

## Sizes and order

Small project: registry + `load_skill` -> loop wiring + prompt +
ADR 0004 amendment -> TUI render + tests (unit: registry dispatch,
permission path; integration: turn with mock LLM calling `load_skill`).
