# Multi-session mode for buran-tui — design spec

- Date: 2026-12-14
- Status: approved design (chat review 2026-12-14); ADR 0016 records the decision
- Owner: @GamePad64 (Alexander)

## Goal

Run and manage many parallel agent sessions from `buran-tui`, in the
spirit of "claude agents" (FleetView): launch background sessions,
watch their statuses, answer permission requests, and switch focus —
without leaving the TUI.

Sessions are grouped by **project** (the directory the session was
started in). The project is not a new backend entity: it is the
session `cwd`, which already drives AGENTS.md and `.mcp.json` loading.

## Non-goals (v1)

- Reconnect to a hub the TUI did not spawn (attach) — comes with the
  v1.5 session store / `--resume` roadmap. The transport is designed so
  attach needs no protocol change.
- Split panes, broadcast prompts, retry of background turns,
  persisted renames, clickable history of other projects' sessions
  (Overview shows live sessions only).

## Architecture

Variant A, "TUI aggregator": one hub process, one actor per session.

```
┌─ buran-tui ────────────────────────────────────────────┐
│                                                        │
│  UI event loop (existing)                              │
│    ├─ Screen::Overview  (new)                          │
│    └─ Screen::Session   (existing single-session view) │
│         ▲                                              │
│         │ UiEvent (mpsc)                               │
│    SessionManager (new)                                │
│    ├─ SessionHandle[0] ─ actor ─ hclient conn ─┐       │
│    ├─ SessionHandle[1] ─ actor ─ hclient conn ─┤       │
│    └─ SessionHandle[N] ─ actor ─ hclient conn ─┘       │
│         │ spawn                                        │ HTTP/WS
│         ▼                                              ▼
└───────────────────── buran serve --listen 127.0.0.1:<port> ──
   (existing code, zero changes; per-connection McpManager)
```

Decisions:

- **One spawned child: the hub.** The UI never spawns per-session
  agents in multi mode. A new session opens a new ACP connection to
  the running hub: `initialize` → `newSession { cwd }`. ADR 0010's
  per-connection factory gives each session its own `McpManager`, so
  process isolation matches today's one-process-per-session model.
- **Hub lifecycle is TUI-owned.** `buran-tui --multi` (or entering
  multi mode) spawns `buran serve --listen 127.0.0.1:<free port>` as
  a child; the hub dies with the TUI. Single-session mode (default)
  keeps today's stdio spawn unchanged.
- **Transport: hclient, not the official HTTP client crate.**
  `agent-client-protocol-http`'s client feature depends on reqwest,
  which is forbidden (AGENTS.md). buran-tui implements a thin
  ACP-over-HTTP client (~hundreds of lines) over hclient: POST for
  requests, SSE/WS for server→client notifications, matching the
  `agent-client-protocol-http` wire format. **Risk:** wire-format
  compatibility must be proven early by a spike against a real
  `serve --listen`.
- **SessionHandle actor.** Each session is a tokio task owning one
  connection; it parses `session/update` (sharing the existing
  `acp_client` logic — ideally one `AcpSession` core over stdio and
  HTTP transports) and feeds `UiEvent`s into an mpsc channel.
- **Background sessions stay live.** Actors keep reading updates and
  buffering transcripts regardless of which screen renders. This is
  what makes Overview badges instant.
- **Projects.** The hub inherits the TUI's cwd, but each session
  passes its own `cwd` in `newSession` (ADR 0013 contract: the agent
  respects it). Overview groups sessions by that cwd; `.mcp.json` and
  AGENTS.md are loaded by the server from the session's project.

## UI

Two full-screen views, switched by a top tab bar (Norton Commander
flavor: F-keys as the secondary mechanism).

Tab bar: `F2 Overview │ ● refactor-auth │ ✓ fix-tests │ F10 Quit`,
plus the current project path on the right. Session tabs carry a
status dot (● streaming, ⏸ permission, ✓ done, ! error).

### Overview

```
 F2 Overview │ ● refactor-auth │ ✓ fix-tests │ F10 Quit          ~/work/buran
 ────────────────────────────────────────────────────────────────────────
 ▸ buran  (~/work/buran)
   ▸ ● refactor-auth        opus      streaming   12m
     ⏸ fix-tests           haiku     permission  3h
     ✓ spike-sse           sonnet    idle        1d
 ▾ pomnu  (~/work/pomnu)
     ⏸ migration-plan      fable     permission  5m
```

- Project sections, collapsible (`▸`/`▾`); cursor walks session rows
  across sections. A project with no live sessions is not shown.
- `Enter` on a session → Session view; if it holds a pending
  permission, the existing permission modal opens immediately.
- `n` — New session: overlay with project (defaults to TUI cwd) and
  an optional initial prompt; on confirm the session starts in the
  background and Overview stays (the FleetView pattern: launch, then
  move on).
- `r` — rename (inline input; TUI-side, `HashMap<SessionId, String>`,
  defaults from `session_title`).
- `k` / `d` / `Del` — kill, with a confirm modal.
- `Esc` — back to the last focused session.
- `Alt-1..9` from the Session view — jump straight to session N.

### Session view

Unchanged, plus `F2`/`Esc` to Overview.

### Permissions

Only the focused session's modal can be on screen at a time.
Background permission requests become `AwaitingPermission` badges;
answering happens by entering the session (one decision place, the
existing modal). No inline y/n in the list (blind-approval risk), no
auto-allow in v1.

## State and errors

```rust
enum SessionStatus { Starting, Idle, Streaming, AwaitingPermission,
                     TurnDone, Error(String), Dead }
```

- `TurnDone` marks "the agent finished and waits for you" on a
  background session; cleared on entry.
- Hub spawn failure or port conflict → multi mode does not open;
  error overlay; single-session mode keeps working.
- Session connection dropped while the hub is alive (checked via
  `GET /health`) → `Error` row, killable; no auto-reconnect in v1.
- Hub death → all sessions `Dead`.
- `newSession { cwd }` rejected → `Error` row with the server's text.
- Input targeting a dead focused session is ignored (row blinks).

```rust
struct MultiState {
    hub: HubProcess,
    sessions: Vec<SessionHandle>,
    focused: Option<SessionId>,
    screen: Screen,                 // Overview | Session
    collapsed: HashSet<PathBuf>,
    renames: HashMap<SessionId, String>,
}
```

Nothing in v1 writes multi-session state to disk; renames are
in-memory.

## Testing

- `SessionHandle` actor against an in-process fake HTTP hub (pattern
  of `client_vs_fake_agent`): handshake, streamed updates, permission,
  disconnect.
- `SessionManager`: background events drive statuses/badges; kill;
  new-with-initial-prompt.
- Overview snapshot renders (pattern of `picker_render`): grouping,
  badges, collapsed sections.
- Integration: real `buran serve --listen` plus the TUI manager, two
  sessions, background text arriving.

## Spike (before implementation)

Prove the wire compatibility risk: hclient WebSocket/POST+SSE client
completes a full ACP `initialize`/`newSession`/`prompt` round trip
against a real `buran serve --listen`. If the `agent-client-protocol-http`
frame encoding cannot be replicated on hclient without distortion,
stop and re-open the transport decision.
