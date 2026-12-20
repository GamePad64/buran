# ADR 0016: buran-tui multi-session mode — one TUI-owned hub, one actor per session

- Status: accepted — implemented 2026-12-14 (branch worktree-multi-session-design)
- Date: 2026-12-14
- Deciders: buran owner (Alexander), via design chat (spec: `docs/superpowers/specs/2026-12-14-multi-session-tui-design.md`)

## Context

Owner wants FleetView-style parallel session management in `buran-tui`.
Constraints already fixed: one process = one session stays the harness
contract (ADR 0009); `buran serve --listen` gives ACP-over-HTTP with a
per-connection factory and no orchestrator (ADR 0010); reqwest is
forbidden, hclient is the only HTTP client (AGENTS.md).

Options weighed: (A) one hub process spawned by the TUI, one actor per
session over hclient; (B) N spawned stdio `serve` children; (C) the
official `agent-client-protocol-http` client crate — rejected, its
client feature drags reqwest.

## Decision

- Multi mode is **opt-in** (`buran-tui --multi`); default single-session
  stdio behavior is unchanged.
- The TUI spawns **one** `buran serve --listen 127.0.0.1:<port>` child
  and opens one ACP connection per session. New sessions are
  connections, not processes; per-connection `McpManager` (ADR 0010)
  preserves isolation. Projects are session `cwd` values passed in
  `newSession` (ADR 0013); the hub serves several projects at once.
- Transport to the hub is a **thin hclient-based ACP-over-HTTP client**
  written in buran-tui, matching the `agent-client-protocol-http` wire
  format; compatibility is gated by a pre-implementation spike.
- UI: two full-screen views (Overview list grouped by project +
  existing Session view) with a tab bar and F-key switching;
  management is new/open/kill/rename; background permission requests
  are answered by entering the session.

## Consequences

- `buran serve` needs **zero changes**; all new code lives in buran-tui.
- Hub death kills all sessions (TUI-owned lifecycle); attach to an
  externally-run hub is deferred to v1.5 with the session store — the
  transport needs no protocol change for it.

## Amendment (2026-12-21): multi is the only mode

The single-session loop is removed; `run_multi` is the only TUI mode.
Each Overview tab owns a rich session view (transcript, input,
permission question) through the same `ui::draw` the old loop used.
`--resume`/`--fork` open startup tabs through the manager's
`load_session`. `--hub` attach ships with a documented limitation: an
external hub speaks the socket dialect, not ACP-over-HTTP, so
attach-mode sessions cannot open new or resumed sessions yet — they
error with actionable wording (full attach is a follow-up).

The hub-link QR overlay was dropped in the same sweep: `_buran/hubLink`
exists only on the socket-dialect hub (`buran-hub`), and the
TUI-owned hub child is `buran serve --listen` (plain
`agent_client_protocol_http`, no `_buran/` extensions), so no
connection path the manager holds can serve it. Porting would require
inventing a hub extension; the connectome QR remains available through
the hub's own surfaces (`buran-hub --connectome`, the webui `/api/qr`).
