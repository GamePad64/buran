# buran-hub — shared sessions: design

- Status: draft (awaiting owner review)
- Date: 2026-12-01
- References: ADR 0002 (permission mapping), 0005 (bundled fs server), 0007/0014
  (transcript store, ATIF v2.0), 0009 (transport mux external), 0010 (`--listen`),
  0011 (subagents)

## Problem

Every buran session today is private to the client that opened it. `buran serve`
is one process = one ACP connection = one session; `session/update` goes to
that connection only, and `prompt` / `session/request_permission` / `fs/*` are
addressed to it. The owner's requirement: **all sessions are shared** — the
ones a WebUI created, the ones a TUI created, and the ones an external ACP
client (Zed) created — visible live, and controllable, from any client, with
remote hosts as a later extension. ACP does not offer a second live client on
a running session, so multiplexing has to live in a process that *is* the sole
ACP client of each agent.

Decision (agreed in design rounds): a **hub** — an agent orchestrator that
owns every agent process, is their only ACP client, and presents itself to
TUI, WebUI and `buran-hub attach` (the stdio bridge Zed talks to) as one
ACP *agent* with many sessions. Transport to the hub is a unix socket.
Remote hosts are out of scope here but the hub-client API is shaped so a
remote hub is just another source.

## Goals / non-goals

Goals:
- One session, many live clients: fan-out of `session/update`, `prompt` from
  any subscriber, first-answer-wins for permission requests.
- Hub is the system service (`systemd --user`), clients find it
  automatically; a client that cannot reach one may start a private hub.
- Zed and any stdio ACP client join through `buran-hub attach`.
- `buran-webui`: separate binary, Svelte + shadcn-svelte SPA (no SSR) served
  from the binary, full control (live feed, prompt, approve/deny, new
  session). The browser is a thin front-end over the same connector library
  the TUI uses.
- `buran-hub install` sets up the user unit.

Non-goals (v1 of the hub): multi-session agent processes (one process per
session), remote/Connectome sources, prompt queueing (second concurrent
`prompt` is rejected), MCP proxying through the hub (the shape is reserved,
see "Reserved: MCP routing"), authentication beyond loopback + token.

## Crates

| Crate | Kind | Role |
|---|---|---|
| `buran` (unchanged bin name; package `buran-agent`) | lib + bin | The agent. No contract change; the hub is an ordinary stdio ACP client to it. |
| `buran-hub` | lib + bin | Orchestrator: registry, agent spawner, fan-out, permission mux, uds listener, `attach` bridge, `install`. |
| `buran-hub-client` | lib | Connector: hub locator, attach/prompt/permission/list API. Used by hub's own `attach`, TUI, WebUI. |
| `buran-tui` | bin | Now built on `buran-hub-client`. |
| `buran-webui` | bin | Serves the SPA, WebSocket to browser, connector to hub. |
| `buran-core` | lib | Config loading/merge (ADR 0003), ATIF types, session-store paths — shared by agent and hub. Extracted from today's `crates/buran/src/{config,atif,store}`; the agent keeps using it. |

Renaming `crates/buran` → package `buran-agent` with `[[bin]] name = "buran"`
keeps the installed command and the ADR-0010 contract intact. The
`buran-core` extraction is a mechanical move done first, before any hub code.

## Hub architecture

### Process and listener

`buran-hub serve` listens on a unix socket (default
`$XDG_RUNTIME_DIR/buran/hub.sock`, fallback `~/.local/state/buran/hub.sock`).
The wire protocol on it is ACP over WebSocket (`agent-client-protocol-http`,
the same server stack ADR 0010 measured at +1.6 MB). HTTP/1.1 + WS only; no
TCP listener in v1 — remote access is ssh tunnel / later Connectome.

On startup the hub writes `~/.local/state/buran/hub.json`
(`{socket, pid, version, started_at}`) and removes it on clean exit; the
locator treats a record whose pid is dead as absent.

### Session registry

```
SessionEntry {
  id,               // agent's sessionId (UUIDv7, = ATIF trajectory id)
  cwd,
  agent: ChildProcess + AcpConnection,   // hub is the sole client
  state: Idle | Turn{cancel} | Dead{reason},
  owner: ClientId,                        // who created it (fs priority)
  subscribers: Set<ClientId>,
}
```

Spawn: `buran serve --cwd <dir>` on stdio; hub runs `initialize` (declaring
client capabilities it fulfills by delegating to subscribers — see
"Client-side capabilities"), then `session/new` (or `session/load` for
restore). One agent process per session; the registry hides this so a
multi-session agent is a later optimization.

`session/load` from the ATIF store is the recovery path for a `Dead` entry:
the entry keeps its id, a new agent process is spawned with `--resume <id>`,
subscribers are re-attached and receive a `session/update` saying the session
was restored.

### Hub as ACP agent

Towards clients the hub implements the ACP agent side:
`initialize`, `session/new`, `session/load`, `session/prompt`, `session/cancel`,
`setSessionMode`, `setSessionModel`, plus one extension method:

- `_buran/hubListSessions` → `[{sessionId, cwd, state, subscribers, owner,
  model, lastActivity}]`.

`session/prompt` carries `cwd` for new sessions via ACP's `cwd` parameter on
`session/new`. Everything else is translated 1:1 to the agent connection;
the hub adds no semantics beyond mux.

### Fan-out and mux rules

- `session/update` from the agent → every subscriber (owner included).
- `prompt` from any subscriber; accepted only when the session is `Idle`,
  else JSON-RPC error `-32000 "session busy"`. No queue in v1.
- `session/cancel` from any subscriber cancels the turn.
- `session/request_permission` (agent → hub) → forwarded to every
  subscriber **except** the originating side is irrelevant (the agent asks,
  humans answer): first response wins; the choice is sent to the agent and
  the other subscribers get `_buran/permissionResolved {requestId, choice}`
  so their dialogs close. Timeouts follow ADR 0002 unchanged.

### Client-side capabilities (fs, terminal)

ACP puts `fs/read_text_file`, `fs/write_text_file`, `terminal/create` on the
client. The hub declares them to the agent and services them by delegating:

1. to the **owner** subscriber if it declared that capability in its
   `initialize`;
2. else to any subscriber that declared it (longest-connected first);
3. else to the **bundled fs MCP server** (ADR 0005) enabled by config —
   the agent already supports this fallback natively, so the hub simply
   withholds the capability in that case.

When the owner disconnects mid-turn the delegation moves to step 2/3 and
the turn continues — "started a task and closed the laptop" must not kill it.
`terminal/create` has no bundled fallback: with no capable subscriber the
agent loses terminal tools honestly (same degradation ADR 0005 describes).

### `buran-hub attach` (stdio ↔ uds bridge)

A thin ACP *client* on stdio and a connector session to the hub on the other
side. It forwards JSON-RPC both ways unchanged, with one job: translate
between the stdio client's `initialize` capabilities and the hub's subscriber
capabilities (so Zed's fs/terminal reach the hub as a subscriber with
capabilities). `attach` uses `buran-hub-client` — the same code path the TUI
and WebUI exercise, so the bridge is tested by every connector test.

### Hub lifecycle from a client (`buran-hub-client` locator)

Order, first hit wins:
1. `--hub <path>` / `BURAN_HUB_SOCKET` explicit;
2. `~/.local/state/buran/hub.json` present and pid alive;
3. `systemctl --user start buran-hub.service` (if `systemctl` exists and the
   unit is installed), then re-check step 2 (up to ~3 s);
4. spawn `buran-hub serve --socket <private path>` as a child of the client
   (sessions live only as long as that client; the UI says so).

Step 4 exists so `buran-tui` keeps working on a machine with no systemd
(Windows, containers) — same code, private socket, documented limitation.

### `buran-hub install`

Writes `~/.config/systemd/user/buran-hub.service`:

```
[Service]
ExecStart=%h/.local/bin/buran-hub serve
Restart=on-failure
```

with the absolute path of the running binary, then `systemctl --user enable
--now buran-hub`. `--print` prints the unit without installing. No sudo.

### WebUI (`buran-webui`)

- Static SPA built with Vite + Svelte 5 + shadcn-svelte, embedded with
  `rust-embed`. Node is a *build-time* dependency only; the release binary
  is self-contained ("one binary, zero runtime deps" holds).
- Server: axum (already in the tree via `agent-client-protocol-http`),
  routes: `/` + assets, `/api/ws` (browser ↔ webui), `/api/sessions`
  (REST convenience over the connector).
- Browser ↔ webui WebSocket carries a small JSON envelope:
  `{type: "session_update" | "permission_request" | "permission_resolved"
  | "sessions", ...}`; inbound `{type: "prompt" | "cancel" | "permission"
  | "new_session" | "attach" | "detach"}`. The webui process is the ACP
  subscriber; the browser is only its remote display.
- fs capability for the browser: the webui declares `fs/*` to the hub and
  implements them itself, rooted at the session's `cwd` (reads/writes outside
  `cwd` are refused). Browser file pickers are not used.
- Screens: session dashboard (group by cwd, state badges), live transcript
  (markdown + tool-call blocks, ATIF-shaped), permission modal, prompt box,
  new-session (directory text input validated server-side).
- Bind `127.0.0.1:8090` by default; `--web-token` optional, auto-generated
  and printed to stderr when `--listen` is non-loopback. Remote v1 = ssh
  port-forward.

### TUI

`buran-tui` keeps its current look; internally it switches from spawning
`buran serve` to the connector (which, per the locator, may end up spawning a
private hub — same UX as today on a systemd-less box). New: session picker
from `hubListSessions`.

## Data flow

```
Zed ──stdio──▶ buran-hub attach ─┐
TUI ─────────────────────────────┤ uds (ACP/WS)  ┌─────────────┐ stdio  ┌──────┐
Browser ─WS─▶ buran-webui ───────┴──────────────▶│  buran-hub  │──────▶│ buran│ ×N
                                                 │ registry    │       │ serve│
                                                 │ fan-out     │       └──────┘
                                                 │ perm mux    │  ATIF store (read on restore)
                                                 └─────────────┘
```

## Error handling

| Case | Behavior |
|---|---|
| Agent process exits mid-turn | entry → `Dead{reason}`; subscribers get `session/update {error}`; `prompt` on it returns `-32000 "session dead; load to restore"`. |
| `session/load` on a Dead id | spawn `buran serve --resume <id>`, re-attach subscribers, emit `restored` update. |
| Second `prompt` while turning | JSON-RPC `-32000 "session busy"`. |
| Owner disconnects mid-turn | fs/terminal delegation moves to another capable subscriber or bundled fs; turn continues. |
| All subscribers disconnect | Session stays alive in the hub (it is the system service). Config `idle_timeout` (default off) may reap Idle sessions later — not in v1. |
| Permission race | First answer sent to agent; others get `permissionResolved`. |
| Hub crash | Agents are children → they die too (orphaned turns lost); on restart hub lists Dead entries from the store so clients can `load` them. |
| Stale `hub.json` | pid not alive → locator ignores it and overwrites on next `serve`. |

## Config

Global `~/.config/buran/config.toml` gains:

```toml
[hub]
socket = ""            # "" = default path
agent_bin = "buran"    # path to the agent binary the hub spawns
bundled_fs_fallback = true
```

Project-level config does not touch `[hub]` — the hub is per-user, not per-project.

## Testing

- Unit (hub): registry transitions, fan-out order, permission first-wins,
  capability delegation fallback chain — with an in-process mock agent
  (implements the ACP agent traits; no process).
- Integration (hub): spawn real `buran-hub` + two connector clients + a
  mock agent; assert both receive the same `session/update` sequence, a
  permission approved by one is reported as resolved to the other, `prompt`
  during a turn is rejected.
- Integration (attach): drive `buran-hub attach` over stdio like Zed would;
  assert `initialize` capabilities propagate to the hub.
- Connector: locator precedence (env > state file > systemd > private spawn)
  with a fake `systemctl` on `PATH`.
- WebUI: axum route tests (static assets served, WS envelope round-trip),
  Svelte store unit tests (vitest) for feed/permission state; one Playwright
  smoke: open page, see session, approve a permission.
- TUI: existing tests keep passing against a private hub.
- Agent: unchanged test suite must stay green after `buran-core` extraction.

CI: existing jobs + a `web` job (`npm ci && npm run build && npx vitest run`)
and embedding the built SPA in the release build.

## Open questions (to record as ADRs during implementation)

1. **Permission semantics with several humans**: first-wins vs. owner-only for
   destructive tool classes (ADR 0002 classes). Proposal: first-wins for all
   classes in v1; owner-only override later if it bites.
2. **Idle session reaping** — whether the hub should ever kill an Idle agent
   process (memory budget ADR 0008 says one process ≈ 10 MB RSS, so dozens
   of idle sessions are affordable).
3. **Hub ↔ agent over stdio vs `--listen`**: stdio keeps the agent unchanged
   and lifecycle tied to the hub; `--listen` would let the hub restart without
   killing agents. v1 = stdio (ADR 0010 says per-connection fresh sessions, so
   `--listen` cannot resume today).

## Definition of Done

- [ ] `buran-hub install` + `systemctl --user start` yields a running hub
      with a live `hub.json`.
- [ ] Two `buran-tui` instances attached to the same session see identical
      `session/update` streams; a permission approved in one closes in the other.
- [ ] `buran-hub attach` works as a Zed custom agent and its fs capability
      reaches the agent.
- [ ] `buran-webui`: dashboard, live feed, prompt, approve/deny, new session
      — all against the system hub.
- [ ] Killing an agent process mid-turn produces a Dead entry that `load`
      restores from the ATIF transcript.
- [ ] `buran-tui` on a machine without systemd still works via a private hub.
- [ ] Agent test suite unchanged and green after `buran-core` extraction.
- [ ] CI green: fmt, clippy, tests, web build.
