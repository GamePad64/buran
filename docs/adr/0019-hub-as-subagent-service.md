# ADR 0019: buran-hub as the subagent service — superseding ADR 0011's process model

- Status: accepted (2026-12-22; supersedes the process model of ADR 0011;
  its permission and injection-hygiene rulings carry over). The MCP facade
  transport is ruled MCP-over-stdio, served in-process by the hub —
  see `docs/superpowers/specs/2026-12-22-hub-subagents-design.md`.
- Date: 2026-12-20 (accepted 2026-12-22)
- Deciders: buran owner (Alexander), design chat

## Context

ADR 0011 (accepted 2026-11-18, not yet implemented) designed v2 delegation
as a bundled `buran subagents` MCP server that itself spawns `buran serve`
children via the ACP SDK. Since then buran-hub (ADR 0015) landed and already
owns every mechanism that server was designed to build a second time: it
spawns agent children (`session/new`), resurrects them from transcripts
(`session/load` on `Dead` entries), multiplexes streaming to subscribers
through a per-session pump, enforces one-turn-per-session (`-32000` busy),
and keeps a registry with child-death watchers. A separate spawner is a
second implementation of the same machinery.

This ADR proposes the hub itself expose delegation as an MCP server. The
harness philosophy is unchanged: `buran serve` still has zero built-in
tools; the subagent surface is still a plain MCP server in the child's
registry — it just lives in the hub process instead of a new binary.

## Decision

- **The hub gains a small MCP-over-stdio (or local HTTP) MCP server**
  speaking the existing hub dialect. Tools:

  - `spawn(prompt, cwd?, model?)` → hub `session/new` + `session/prompt`;
    returns the hub session id immediately (ADR 0015 §3: the hub never
    parks on a turn).
  - `send(session_id, prompt)` → prompt into a live session; the existing
    `-32000` busy error is the backpressure signal.
  - `wait(session_id, timeout?)` → subscribe to the session pump until the
    turn-completion marker; the final assistant text is the tool result.
    A `Dead` session id resolves from the transcript (ADR 0015 §8) instead
    of failing.
  - `list()` → mirrors `_buran/hubListSessions`, free.

  (ADR 0011 shipped only `spawn`/`wait`; `send`/`interrupt` were deferred
  v2.1 open questions. The hub dialect makes `send` nearly free, so it
  ships in v1 of this service.)

- **Depth ≤ 2, enforced hub-side, mechanically.** The hub knows the caller:
  a `spawn` arriving from a session that is itself in the registry is a
  child spawning a grandchild — rejected unless depth policy allows. No
  config filtering of the child's MCP registry is needed for correctness
  (it remains available as a defense-in-depth option).

- **Child permissions: parent inherits the parent's chain.** A child's
  `session/request_permission` routes through the hub's existing
  broadcast + first-reply-wins machinery (ADR 0015 §5) to the subscribers
  of the *parent's* session. Default policy: `allow_all` stays the v2
  default exactly as ruled in ADR 0011, with the same injection-hygiene
  caveat carried over verbatim.

- **`wait` cannot deadlock on the caller's own turn.** The registry gives
  the hub the parent→child relation for free: `wait` on a session id that
  is an ancestor of (or equal to) the caller's own session is rejected
  with a clear error.

- **Auto-injection of the subagent MCP server into spawned children**
  (unless the child config explicitly disables it). Children of depth 2
  receive the server without the `spawn` tool — the depth cap makes it
  inert anyway, but withholding it keeps the model's tool list honest.

- **Config `[hub]` section** (currently deferred per ADR 0015's final
  rulings) becomes the natural home for `subagents.enabled` (default
  false, opt-in), `max_children`, `timeout_secs` — ADR 0011's knobs move
  here rather than disappearing.

## Consequences

- v2's `buran-subagents` binary is struck from the roadmap; delegation
  becomes ~a hub-side facade over mechanisms that already exist and are
  already e2e-tested (`crates/buran-hub/tests/e2e.rs`, `restore.rs`).
- Sessions spawned via the service are ordinary hub sessions: webui/TUI
  subscribers can watch a subagent live, and `Dead` children are
  resurrectable — neither was true under ADR 0011's model.
- v3 (cross-machine workers, `ssh host -- buran serve`) is untouched:
  it reuses the same `spawn`/`send`/`wait` interface with a different
  transport behind it.
- The hub's "on the critical path of every prompt" risk (ADR 0015) now
  also covers subagent sessions — same blast radius, accepted for v1 as
  before.
- ADR 0011's sharp edge (parent session id exported process-globally via
  `BURAN_SESSION_ID`) disappears: the hub knows parentage structurally,
  not via environment.

## Open questions

- MCP-over-stdio vs a loopback HTTP endpoint for the hub's MCP facade:
  stdio keeps "MCP = child process" uniform but means the hub spawns a
  tiny helper per agent; loopback HTTP reuses the hub's existing listener
  plumbing. Lean loopback HTTP, decide at implementation time.
- Transcript marking for children (`subagent_of`) — the parent id is now
  a hub id, not a process env; decide whether the transcript head records
  it or the hub registry alone is authoritative.
