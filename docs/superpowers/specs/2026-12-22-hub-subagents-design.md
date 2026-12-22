# Design: buran-hub as the subagent service (ADR 0019 implementation)

Date: 2026-12-22. Status: approved in chat, 2026-12-22.
Supersedes the process model of ADR 0011; ADR 0019 moves to Accepted.

## Goal

Move subagent delegation from the monolith's `buran subagents` MCP server
(spawn-process children, ADR 0011) into buran-hub: spawned subagents are
ordinary hub sessions, visible to TUI/webui subscribers and resurrectable
from transcripts. The hub gains `send`/`list`, enabling parent-coordinated
agent-to-agent messaging (sibling contact goes through the parent calling
tools with ids from `list()`). Peer-to-peer mailboxes remain out of scope
(A2A = v3).

## Decisions (fixed with the owner)

1. **Transport: MCP-over-stdio.** The facade is a plain MCP server, not a
   loopback HTTP endpoint — this resolves ADR 0019's open question in
   favor of stdio uniformity ("MCP = child process"). No helper spawn per
   agent: the hub serves it in-process over its own stdio plumbing
   (detail below).
2. **Entry point: hub is the engine, monolith is the CLI.** The MCP server
   implementation lives in `crates/buran-hub/src/subagents_mcp.rs`, talking
   to `RegistryHandle`/`SessionMux` through internal APIs (no network hop
   to itself). The `buran` CLI keeps a thin `buran subagents` command that
   reports hub status (state file, ADR 0020) and prints registration
   guidance; the delegation logic in `crates/buran/src/subagents.rs`
   (ADR 0011 process model) is deleted.
3. **Tool set v1: `spawn` / `send` / `wait` / `list`.** `interrupt` is
   deferred (v2.1).

## Architecture

- **`subagents_mcp.rs` (buran-hub).** An in-process `rmcp` ServerHandler
  served over stdio from the hub process (the hub is the parent of the
  agent child processes that list it in `.mcp.json`; the hub multiplexes
  calls into its registry directly). Tools:
  - `spawn(prompt, cwd?, model?)` → hub `session/new` (with the prompt
    injected) + immediate return of the hub session id; the hub never
    parks on a turn (ADR 0015 §3).
  - `send(session_id, prompt)` → prompt into a live session; the existing
    `-32000 busy` mux error is the backpressure signal, surfaced verbatim
    in the tool result.
  - `wait(session_id, timeout?)` → subscribe to the session pump until
    the turn-completion marker; the final assistant text is the tool
    result. A `Dead` session resolves the final text from its transcript
    (resurrection path, already e2e-tested) instead of failing.
  - `list()` → mirror of `_buran/hubListSessions` (id, state, model,
    `subagent_of` marker).
- **Caller identity and depth ≤ 2, hub-side.** The MCP call carries the
  calling agent's hub session id (stdio connection is per agent session;
  the hub associates the connection with the session at spawn time —
  structurally, not via environment, which removes ADR 0011's
  `BURAN_SESSION_ID` sharp edge). A `spawn` from a session that is itself
  a child is rejected unless depth policy allows; depth-2 children get
  the server without `spawn` (honest tool list).
- **Self/wait deadlock guard:** `wait`/`send` on the caller's own session
  or any ancestor → clear error.
- **Permissions:** a child's `session/request_permission` routes through
  the hub's broadcast + first-reply-wins machinery to the *parent's*
  session subscribers. Default policy `allow_all` carries over from
  ADR 0011. Injection-hygiene framing (bidi/zero-width filter) carries
  over verbatim.
- **Transcript marking:** `subagent_of` is recorded in the child's
  transcript head by the hub at `spawn` time (hub id of the parent); the
  registry is the runtime authority, the transcript is the durable
  record. `buran sessions` keeps showing the marker.

## Config

- The existing `[subagents]` section is kept unchanged — `enabled`
  (default **false**, opt-in), `max_children`, `timeout_secs`, `model`.
  ADR 0011's knobs do not move to `[hub.subagents]`: renaming a working
  section breaks existing configs for no gain. The section becomes the
  single source of truth for the hub-side service.
- No deprecation machinery: the old process model's code is deleted, the
  config section survives as-is.
- Session registration stays pure config: the doctor/first-run flow
  offers to add the subagents MCP server entry to `.mcp.json` (a config
  line, no harness code branch). The harness still knows nothing about
  subagents.

## Monolith changes

- Delete `crates/buran/src/subagents.rs` and its spawn/wait driver.
- `buran subagents` → thin status command: shows whether the hub is
  running, whether `[subagents].enabled` is set, the live child list
  (via the hub state file / registry snapshot), and prints the
  `.mcp.json` registration snippet otherwise.
- `tests/subagents_server.rs` and `tests/cli_subagents.rs` are reworked:
  delegation e2e moves to `buran-hub/tests/`; the monolith keeps a test
  for the thin CLI status command.

## Testing

- `buran-hub/tests/subagents_e2e.rs`: spawn → session/update stream →
  `wait` returns the final text (MockTransport-backed LLM, as in the
  existing hub e2e); `send` into a busy session → `-32000` surfaced;
  `wait` on a Dead child → final text from transcript; child `spawn`
  rejected (depth); `wait` on an ancestor rejected; cap enforcement
  (`max_children`).
- Registry/transcript: `subagent_of` head marker written and listed.
- Monolith: thin CLI status output against a running hub fixture and a
  non-running hub.

## Out of scope (v1)

`interrupt`, peer-to-peer sibling channels/mailboxes, A2A, depth > 2,
cross-machine workers (v3 reuses the same tool interface over a
different transport).

## Security posture (final-fix I3, recorded 2026-12-22)

Facade callers may operate on ALL sessions of their hub: `list`/`send`/`wait`
accept any live hub session id — depth restricts only `spawn`, and the
ancestor guard is one step (a child cannot wait on its parent). This is
accepted deliberately under the single-user, local-hub trust model: every
facade caller is an agent process spawned by the user's own hub, inside the
user's own security perimeter, so per-session scoping would be a permission
system without a threat to answer. Cross-user / multi-tenant isolation is
v3/A2A territory (opaque tasks, worker perimeters per the roadmap); when
that lands, this wide scope is the thing that must be narrowed first.
