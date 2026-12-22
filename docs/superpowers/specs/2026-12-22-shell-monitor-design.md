# Shell tools: timed exec, background, notification (monitor) — design

- Date: 2026-12-22
- Status: draft
- References: hub-subagents design (2026-12-22), ADR 0020 (session catalog), ADR 0022 (packaging)
- Comparative research: pi (badlogic/pi-mono), opencode (sst/opencode v2.6.6), Claude Code — see appendix

## 1. Problem

The agent needs to run shell commands that outlive a single tool call: builds,
dev servers, watchers, tests. Today `shell-mcp` has the core mechanism
(`run_command` with timeout → process keeps running, `check_status`, `kill`,
`write_stdin`), but:

- the agent has no way to learn a background process **finished** except by
  polling `check_status`;
- output truncation is a head-cut only, losing the tail where errors live;
- process/session ownership is implicit.

"Monitor" is not a new tool. Comparative research shows two of the three
reference harnesses (pi, opencode) have no monitor tool at all; the third
(Claude Code) uses a blocking-wait tool only as an escape hatch. The
consensus design: **timed exec + background are one mechanism, completion is
pushed to the agent.**

## 2. Model (FIXED by discussion)

1. `run_command` waits up to `timeout_ms`. On timeout the process is **not
   killed** — it keeps running in the proc table and the call returns
   `running: true` + `pid`. (Already implemented.)
2. There is **no** `background` flag, **no** blocking `wait` tool, and
   **no** in-code polling prohibition. The timeout is the backgrounding
   mechanism; the tool description teaches the model the protocol:
   - "A timeout does not kill the command; you will be notified automatically
     when it finishes. Do not poll `check_status` in a loop."
   - Short work gets a real timeout; only genuinely long commands should
     hit the timeout.
3. When a background process exits, shell-mcp emits a **completion event**;
   the hub delivers it to the owning session as an injected notification
   (opencode's `<background-result>` pattern). Idle sessions wake; busy
   sessions get the notification queued into the current turn flow; the
   result carries command, exit code, and captured output (truncated,
   with full-output path).

## 3. Architecture

### 3.1 Ownership / lifecycle (session involvement)

`shell-mcp` runs **in-process per agent** (`buran tool shell`, stdio MCP —
ADR 0022). One agent process = one session = one `ProcTable`, so:

- **pids are already session-scoped** — no cross-session kill risk. Record
  this as an invariant: shell-mcp must never become a shared multi-session
  server without adding explicit session keys to the proc table.
- **Session death kills processes**: when the agent process exits, its child
  processes are its own children; add a shutdown sweep in shell-mcp's serve
  loop (process-group SIGTERM → grace `kill_grace_ms` → SIGKILL), mirroring
  pi's `killTrackedDetachedChildren`. The hub side does nothing special.
- **No survival across restart** (known gap, recorded — precedent: ADR 0020
  known gaps). Hub restart kills the agent child, which kills the procs.
  opencode survives restarts; that is YAGNI for v1.

### 3.2 Completion events: shell-mcp → hub

shell-mcp is a stdio MCP server; it has no back-channel to the hub. Options
compared:

- (rejected) Pure progress-notification forwarding: the agent's MCP manager
  already routes `notifications/progress` (see
  `crates/buran/src/mcp/manager.rs`), but a progress stream dies with its
  tool call — it cannot deliver an exit that happens minutes later.

- **(chosen) Agent-side watcher + injected result.** The agent process keeps
  subscription: after any `run_command` returns `running: true`, the agent
  spawns a task that calls `check_status`-with-block (`wait_exit`, a new
  **internal MCP tool**, not advertised to the model) and, on exit, injects
  the result into the session via the same path subagents use
  (`subagents_mcp::send` semantics: turn-marker / drain-window wake,
  busy-queue). The LLM loop sees it as an injected system notification
  `<shell-result pid=… exit=… command=…>` with truncated output.

  Why not a hub event bus: the hub never sees MCP tool traffic (tools are
  agent-local by architecture); routing shell events through the hub would
   add a hub API for something the agent already owns. The hub's existing
  wake machinery is reused only for the *delivery* step (idle wake /
  busy queue), which is exactly what subagents built.

- (rejected) Blocking `wait` tool advertised to the model: one more tool,
  model-owned polling discipline; the push path makes it redundant. If
  short-wait ergonomics ever demand it, it is an evening of work on top of
  the existing `take_new_output` loop.

- (rejected) Separate monitor MCP server: same code, extra process, no gain.

### 3.3 Output handling

- Truncation: **head + tail**, half the byte budget each, cut at UTF-8 and
  line boundaries, with an explicit cut note
  (`[lines A-B of N cut; full output: <path>]`) — opencode's `keepEnds`.
- Full output spills to a file under the session's data dir
  (`<session-dir>/shell/<pid>.out`), retention: reuse the session
  transcript retention policy (default 7 days — matches opencode).
- In-memory ring buffers in `ProcTable` stay bounded by `max_output_bytes`
  (existing behavior, unchanged).
- Environment for capture-friendliness (from opencode): spawn with
  `TERM=dumb`, `NO_COLOR=1`, `PAGER=cat`, `GIT_PAGER=cat` — pagers and
  progress bars otherwise hang background capture.

### 3.4 Notification delivery (hub side)

Reuse the subagents delivery contract verbatim (2026-12-22 design):

- idle session → wake with an injected `<shell-result>` user notification;
- busy session → queued behind the current turn (drain-window rules already
  handle the just-ended race);
- closed/dead session → notification is dropped; the captured output file
  remains on disk (transcript retention applies). Honest loss, no resurrection.

### 3.5 Tool surface after this design

Advertised to the model (3): `run_command`, `check_status` (escape hatch,
"give me the tail now" — description explicitly discourages polling loops),
`kill`. `write_stdin` stays (interactive prompts). Internal (1, not
advertised): `wait_exit(pid, timeout_ms)`.

## 4. Non-goals (v1)

- Processes surviving hub/agent restart (known gap).
- A `background` flag, a blocking `wait` tool, polling enforcement in code.
- Cross-session/shared proc tables, multi-session shell-mcp.
- Pattern matching in wait (`wait_for_pattern`) — YAGNI until a real need.

## 5. Testing

- shell-mcp unit: head+tail truncation boundaries (bytes, lines, UTF-8),
  cut notes, spill-file naming, env sanitization, shutdown sweep kills the
  process group.
- Agent-side watcher: `run_command` returning `running: true` spawns the
  watcher; exit produces exactly one injected `<shell-result>` (dedupe);
  watcher drop on session shutdown.
- Delivery: idle wake / busy queue / dead-session drop — reuse the
  subagents delivery test matrix with a shell event as the payload.
- MCP: `wait_exit` is present in the server's tool list handling but NOT
  advertised in tool descriptions injected into the prompt.

## 6. Open questions

- Should `check_status` also accept multiple pids (one call, many tails)?
  Default: no (YAGNI).
- Notification verbosity: full truncated output inline vs. output path only
  with a size threshold (e.g. inline ≤ 4 KiB). Default: inline if it fits
  the truncation budget, else path + tail.

## Appendix: comparative research (summary)

- **pi**: no background mechanism at all. One blocking bash tool, optional
  timeout in seconds (no default), timeout → process-group SIGKILL; tail
  truncation 2000 lines / 50 KB with temp-file spill; UI-only throttled
  streaming; backgrounded descendants handled implicitly via inherited
  pipes + 100 ms idle grace.
- **opencode**: `shell` tool, timeout default 120 s / cap 600 s; timeout
  does NOT kill — the command backgrounds; `background: true` for explicit
  start. No polling tools; on exit a bus event resumes the agent with
  `<background-result>` (state, command, output). Head+tail truncation
  (2000 lines / 50 KiB, configurable), 64 MiB capture cap, full output
  files with 7-day retention, restart survival via stored metadata.
- **Claude Code**: `run_in_background` + output-read/kill tools + blocking
  Monitor (sleep until pattern/exit/timeout); background exit wakes the
  agent via a task notification.
