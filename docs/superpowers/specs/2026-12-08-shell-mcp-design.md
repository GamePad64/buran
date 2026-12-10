# shell-mcp — design spec

Date: 2026-12-08
Status: approved in brainstorming, awaiting implementation plan
Owners: @GamePad64 (Alexander)

## Summary

`shell-mcp` is an independent binary crate in the buran workspace: an
MCP-over-stdio server that exposes shell execution with process
management to any agent. Like ACT, it is a *tool layer*, not part of
the harness: buran's code contains no branch about it — only docs and
an example `.mcp.json` entry.

## Goals / non-goals

Goals:

- One binary, zero runtime dependencies, MCP-over-stdio transport.
- `run_command` plus management of long-lived processes
  (`write_stdin`, `check_status`, `kill`).
- Timeout and output-size limits as guardrails (defaults overridable
  per call and capped globally by CLI flags).

Non-goals (explicit):

- No root-dir sandbox: the perimeter belongs to the client side of the
  agent (the buran philosophy — the harness/owner controls what the
  agent may touch, the tool does not pretend to contain it).
- No command blocklists: trivially bypassed via shell quoting, gives
  false confidence.
- No daemon / multi-client mode: one process = one MCP client, stdio.
- No HTTP, no hclient: this crate has no network surface.

## Tools

### `run_command`

Input: `{ command: string, cwd?: string, timeout_ms?: u64, max_output_bytes?: u64 }`

- `command` is a shell string, executed as `$SHELL -c <command>`
  (fallback `bash -c`, then `sh -c`). Pipes, `&&`, env expansion work.
- Environment is inherited; `cwd` defaults to the server's cwd.
- Timeout: the effective limit is `min(timeout_ms, global_max)`.
  - If the command **finishes** in time: result with exit code,
    stdout, stderr.
  - If the command **does not finish**: it is *not* killed. It is
    registered in the process table and the result returns
    `exit_code: null, running: true` so the model can keep working
    with it (servers, watchers, interactive programs).
- Output: both stdout and stderr are drained concurrently (avoids
  pipe-full deadlock). Streams are capped at the effective byte
  limit each; overflow sets `truncated: true` and keeps head bytes
  only.
- Output: `{ pid, exit_code: u32|null, running: bool, stdout, stderr,
  truncated, duration_ms }`.
- RULING (implementation deviation, recorded): `exit_code` is
  `i32|null`, not `u32|null` — a killed child is encoded as
  `128 + signal` (POSIX convention), and i32 carries that without a
  wrap; matches `ExitStatus::code()`/`signal()` on Unix.

### `write_stdin`

Input: `{ pid, data, close_stdin?: bool }`. Writes `data` to the
process's stdin; optionally closes it (for programs that read to EOF,
like `cat`). Errors with "unknown pid" if not present; "not running"
if the process already exited.

### `check_status`

Input: `{ pid }`. Returns `{ running, exit_code?, stdout_tail,
stderr_tail }`. Reads are incremental per pid: the server keeps a
read offset per process, so repeated calls return only *new* output
(one client per server, so a client-side cursor is unnecessary).
- RULING (implementation deviation, recorded): the fields are
  `stdout` / `stderr` (deltas), not `stdout_tail` / `stderr_tail` —
  same incremental semantics, plain names.

### `kill`

Input: `{ pid }`. Sends SIGTERM; after `--kill-grace-ms` (default
3000) escalates to SIGKILL if still alive. Returns `{ killed: bool }`.

## Process table

In-memory `Arc<Mutex<HashMap<u32, ProcEntry>>>` in the handler.
`ProcEntry` holds the child handle, stdin writer, ring buffers of the
two output streams (bounded at the per-process output cap), exit
status, read cursors, timestamps. Finished processes stay in the
table (result + tails remain queryable) until replaced or the server
exits; pids are monotonic per-server (not OS pids) to keep them small
and stable.

At shutdown, all live children get SIGKILL (tokio `kill_on_drop(true)`
as the backstop plus an explicit sweep on the shutdown path).

## Limits

CLI flags (global caps/defaults):

- `--max-timeout-ms` (default 120000)
- `--max-output-bytes` (default 262144, per stream)
- `--kill-grace-ms` (default 3000)

Per-call `timeout_ms` / `max_output_bytes` are clamped to the global
caps. Exceeding a cap is not an error — it truncates.

## Errors

`thiserror` internally; surfaced as rmcp `ErrorData` tool errors:
unknown pid, stdin closed, process already exited, `cwd` not found.
Logs go to stderr only (stdout is the MCP channel).

## CLI

`shell-mcp serve [flags]` (also the default subcommand) — runs the
stdio server. `clap` derive. No other subcommands in v1 (a `exec`
one-shot mode is deliberately deferred).

## Crate placement and dependencies

- Path: `crates/shell-mcp`, bin `shell-mcp`, edition 2024, MIT,
  independent versioning (it may be published separately later).
- Deps: `rmcp` (server features + `transport-io`), `tokio`,
  `serde`/`serde_json`, `clap`, `tracing`, `tracing-subscriber`,
  `thiserror`. Workspace `workspace.dependencies` entries where
  shared.
- Conformance with workspace standards: rust-toolchain `channel =
  "stable"`, `cargo clippy -- -D warnings`, `cargo fmt --check`,
  conventional commits, American English.

## Testing

- Unit: clamping logic, truncation accounting, ring-buffer cursors,
  pid lifecycle transitions.
- Integration (in-process rmcp service + client): `echo` round-trip;
  `cat` with stdin write + close; `sleep 60` with a short timeout →
  `running: true` → `check_status` → `kill`; truncation with
  `yes | head -c` at tiny caps; unknown-pid errors. No real HTTP, no
  external test servers.

## buran integration (docs only)

- README section: recommended `shell-mcp` entry in `.mcp.json`
  (`{"command": "shell-mcp"}`).
- No code, config schema, or doctor changes in buran itself.

## Open questions (decided, recorded here)

- Command interpretation: shell string via `$SHELL -c` (chosen over
  argv array — standard for agent shell tools, friendlier to LLMs).
- Process manager scope: full stdin/status/kill (chosen over
  stateless-only and over adding fs tools — the latter duplicate the
  bundled fs MCP server).
