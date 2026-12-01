# ADR 0015: The session hub
**Status**: Accepted
**Date**: 2026-12-01
**References**:
- Design spec: `docs/superpowers/specs/2026-12-01-buran-hub-design.md`
- ADR 0002 (permission mapping), ADR 0005 (bundled fs fallback), ADR 0010 (ACP over HTTP listener), ADR 0008 (resource budgets)

## Context

Standalone buran is one process per session: `buran-tui`, Zed, and the WebUI each spawn their own `buran serve` child, and two clients can never share one live conversation. The hub closes that gap: one long-lived process owns every agent child, multiplexes clients onto shared sessions over a unix socket, and keeps a registry that survives individual clients (and individual agents).

This ADR records the v1 decisions and resolves the design spec's three open questions. It does not revisit anything FIXED in AGENTS.md.

## Decisions

### 1. Wire dialect: length-delimited JSON over a unix socket (not ACP-over-WebSocket)

The spec proposed the `agent-client-protocol-http` server stack (the ADR 0010 measurement: +1.6 MB). The implementation kept a smaller dialect: a `b'J'` handshake byte followed by `u32`-LE-length-framed JSON (`buran_hub_client::framing`), because the client side already spoke exactly that and both ends stay on one codec; the axum/WS stack would have added a transport no shipped client uses. The socket lives at `$XDG_RUNTIME_DIR/buran/hub.sock` (fallback `~/.local/state/buran/hub.sock`); the locator precedence is explicit path > `BURAN_HUB_SOCKET` > state record > systemd unit > private spawn. `buran-hub attach` bridges stdio clients (Zed) onto the same socket verbatim.

### 2. Agents are stdio children spawned at `session/new`, resumed at `session/load` (open question 3: resolved — stdio)

**stdio to agents is the v1 answer.** The hub is the sole ACP client of each `buran serve` child; the child's lifecycle is tied to the hub's connection (the SDK's child guard kills the whole process group when the connection drops). `--listen` (ADR 0010) was rejected for v1 because it cannot resume sessions — per-connection fresh sessions only — so hub-restart-without-killing-agents is unattainable with it today. Revisit when `--listen` gains resume.

Namespace rule: the agent mints its own session id (its ATIF trajectory uuidv7); the hub mints hub ids (`hub-<millis>-<n>`). Every request is translated hub→agent and every notification agent→hub (`ProcessLink::wire_session` + the update pump's `sessionId` rewrite). `session/new` spawns the agent fresh; `session/load` spawns `buran serve --resume <id>`, and the resumed child replays the stored transcript as `session/update` notifications before its load response.

### 3. Streaming: the socket dialect resolves `session/prompt` when the turn spawns

The hub's `session/prompt` does NOT park on the agent's full turn: it auto-subscribes the prompting connection (and `session/new`/`session/load` subscribe their callers likewise), spawns the turn worker, and returns immediately. Chunks stream to every subscriber through the session pump while the turn runs; a detached completion task owns the turn lock and the supervisor guard, so the busy rule still holds and a hub shutdown mid-turn still cancels the agent.

### 4. Prompt muxing: one turn per session, no queue

A per-session lock admits exactly one turn; a second concurrent prompt is rejected with the JSON-RPC error `-32000 "session is busy with another turn"`. No queue in v1 — the client retries when the turn ends.

### 5. Permissions: first-reply-wins across all subscribers (open question 1: resolved — first-wins in v1)

The hub mints hub-wide permission request ids (invariant: concurrent questions never collide), broadcasts the question to every subscriber, and the first `_buran/permissionReply` is the only answer the agent sees. Every subscriber then receives `_buran/permissionResolved {requestId, choice}` — including when the agent forward fails (an error marker instead of a choice) — so no subscriber keeps a forever-pending dialog. A late reply for a settled id is rejected with `already resolved`.

Owner-only override for destructive tool classes (ADR 0002) is deferred: first-wins is the correct default for "several humans watching one agent", and the resolved-notification keeps losers consistent. Revisit only if it bites in practice.

### 6. Idle sessions: no reaping (open question 2: resolved — no idle-reap in v1)

The hub never kills an idle agent. ADR 0008 budgets one process at roughly 10 MB RSS, so dozens of idle sessions are affordable, and reaping would break the "resume later" promise (the transcript survives, but the in-memory session state would not). Reaping is a memory-pressure feature for a future version, and it belongs behind an explicit config knob, not a silent default.

### 7. Capability delegation: owner first, then longest-connected subscriber, then the bundled fs fallback

The hub advertises fs/terminal to the spawned agent only when it can honor them. `initialize` registers each connection's client capabilities with the delegator; `fs/*` and `terminal/*` requests route to the session owner first, then capable subscribers in longest-connected order (5 s per attempt), and finally — for fs only — to the agent's bundled fs MCP server (ADR 0005, one config line). Terminal has no fallback and is withheld honestly.

### 8. Agent death is a first-class event

Each spawned link runs a child-death watcher on the SDK connection's `terminated()` future. Death (crash, SIGKILL, clean EOF) announces through a mux channel; the hub detaches the link and flips the registry entry to `Dead { reason }` without any prompt having to fail first. `session/load` on a Dead entry resurrects: fresh `--resume` child, subscribers re-attached, `_buran/sessionUpdated` broadcast.

### 9. Mock-LLM sandboxing in cross-binary tests

`hclient-mock` is in-process by design, so a `buran serve` CHILD cannot share the test's mock transport, and AGENTS.md forbids spawning real HTTP servers in tests. The e2e suite therefore runs real agent children against an unroutable provider URL (`http://mock.invalid/v1`) with `permissions.policy = "allow_all"`: the hub-side contract (streaming fan-out, muxing, liveness, restore) is exercised against real processes, while LLM content assertions stay in the in-process suites (`buran-agent` tests with `MockTransport`, mux unit tests with `MockAgent`). If the owner later wants an env-injected transport hook in `buran serve`, the e2e tests can grow content assertions without structural change.

### 10. WebUI: REST + WS envelope bridge over the same hub

`buran-webui` locates (or spawns) the hub through the shared connector, serves the built SPA from `rust-embed` (build-time only: `npm ci && npm run build` precedes `cargo build` — CI enforces the order), and bridges browser WS envelopes onto the hub dialect. Browser fs requests are cwd-restricted (`../`, absolute paths, symlinks refused); non-loopback binds require the token.

## Consequences

- One hub process per user (not per project): sessions from different directories coexist; a session's cwd is pinned at creation and `load` rejects a cwd mismatch.
- The hub is on the critical path of every prompt: a hub crash kills all agent children (stdio lifecycle). Acceptable for v1; `--listen` resume (open question 3 revisited) is the escape hatch.
- `session/set_mode` / `session/set_model` forward verbatim to the agent connection (untyped request); the hub adds no semantics.
- Registry listing (`_buran/hubListSessions`) mirrors mux liveness: Dead entries are loadable, Live entries are not.
- Cross-binary e2e evidence lives in `crates/buran-hub/tests/e2e.rs` (two-client fan-out, first-wins permission routing, busy rejection, kill→Dead→restore, capability handshake) and `tests/restore.rs` (real SIGKILL of the hub's own child, real transcript resurrection).

## Open questions (parked)

- Hub restart without killing agents (needs `--listen` resume, ADR 0010).
- Owner-only permission override for destructive tool classes (ADR 0002 classes).
- Idle reaping behind an explicit memory-pressure config knob (ADR 0008).
- TCP listener for remote hubs (ssh tunnel is the v1 recipe; ADR 0010's reverse-proxy stance applies).

## Final-fix rulings (2026-12-01 whole-branch review)

- **Inbound agent requests (B1)**: the hub's client-side ACP connection now registers `on_receive_request_from(Client, …)` handlers for `session/request_permission` (routed into `SessionMux::agent_request_permission` — broadcast, first reply wins, the winning outcome answers the agent's JSON-RPC request; the agent's wire request id rides `PermissionRequestParams::agent_request_id` for correlation while the hub still mints the broadcast id per invariant M-2) and `fs/read_text_file` / `fs/write_text_file` / `terminal/create` (routed into the `Delegator` chain; a clean internal error answers a `NoDelegate`). The inverted `ProcessLink::request_permission` (hub asking the agent for permission) is gone: in ACP permission requests flow agent→client.
- **`[hub]` config section (I1) — DEFERRED**: implementing `[hub] socket/agent_bin/bundled_fs_fallback` in buran-core config plus hub-server plumbing exceeds the fix-wave budget (the hub currently reads no config file at all; `--socket` on the CLI plus state-file discovery covers the deployed surface). Until a follow-up lands: socket via `buran-hub serve --socket`, `agent_bin` via the registry entry, `bundled_fs_fallback` default true. This is the recorded deferral decision, not an omission.
- **Client-supplied `mcp_servers` (I3) — rejected, not ignored**: `session/new` with a non-empty `mcp_servers` list errors clearly; hub v1 is server-side-config-only (wire-compatible: existing clients send empty lists).
- **Single update delivery path (M5)**: per-connection all-sessions sinks (`subscribe_updates`) are the only fan-out; per-session `subscribe` is bookkeeping/pump-priming, and the duplicate all-sessions + per-session double delivery is gone. Mux envelopes are named (`{method, params}`), `permissionResolved` carries `request_id` snake_case matching `permissionRequest` (M1), and the webui pump translates `session/update`, `_buran/permissionRequest`, `_buran/permissionResolved` into browser envelopes (B2).
