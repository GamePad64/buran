# shell-mcp

MCP server over stdio for shell execution and process management. One binary, no sandbox, no command blocklists — it exposes four tools and gets out of the way.

Pairs well with [buran](../../README.md) as its shell tool layer, but works with any MCP client.

## Tools

### `run_command`

Runs a shell command via `$SHELL -c` and waits up to the timeout for it to finish.

Parameters:

- `command` (string, required) — shell command line, executed via `$SHELL -c`.
- `cwd` (string, optional) — working directory for the command.
- `timeout_ms` (integer, optional) — per-call timeout in milliseconds, clamped to the server cap (`--max-timeout-ms`, default 120000).
- `max_output_bytes` (integer, optional) — per-call cap on the returned payload in bytes, clamped to the server cap (`--max-output-bytes`, default 262144).

Returns `{pid, exit_code, running, stdout, stderr, truncated, duration_ms}`.

Timing out is not a kill: if the command does not finish within the timeout, the call returns `running: true`, `exit_code: null` with whatever output was captured, and the process stays in the table. Continue with `check_status` or stop it with `kill`.

Output accounting:

- `max_output_bytes` applies to stdout and stderr **each**, so a single return can carry up to 2× the cap. Both are cut at a UTF-8 char boundary.
- In-process buffers are bounded separately by the spawn-time global cap (the `--max-output-bytes` value) with drop-oldest on overflow, so a chatty process that nobody reads cannot grow memory without limit.
- `truncated` reflects buffer overflow only: it is sticky — from the first dropped byte onward it stays `true` for that process. A per-call payload cut (`max_output_bytes`) sets `truncated` in that response only.

### `write_stdin`

Writes to a running command's stdin.

Parameters: `pid` (required), `data` (string, required), `close_stdin` (boolean, optional — closes stdin after writing, signals EOF).

Returns `{ok: true}`. Unknown pid or already-closed stdin is an invalid-params error.

### `check_status`

Returns an incremental `OutputDelta` for a pid: `{running, exit_code, stdout, stderr, truncated}`. Each call returns only the output produced since the previous read (per-stream cursors), so polling gives you the tail without duplication. `truncated` reports sticky buffer-overflow state (true from the first dropped byte onward).

### `kill`

Terminates a running command: SIGTERM first, SIGKILL after the grace period (`--kill-grace-ms`, default 3000). Returns `{killed}` — `false` if the process had already exited.

## CLI

```
shell-mcp serve [FLAGS]     # `serve` is the default subcommand
  --max-timeout-ms <MS>      cap on per-call timeout_ms (default 120000)
  --max-output-bytes <N>     cap on per-call output and buffer size (default 262144)
  --kill-grace-ms <MS>       SIGTERM → SIGKILL grace period (default 3000)
```

Logs go to stderr only; stdout is the MCP JSON-RPC channel. On SIGINT/SIGTERM the server sweeps live children (SIGTERM, then SIGKILL after the grace period) before exiting.

## Security model

There is none, on purpose: no sandbox, no allowlists, no command rewriting. Commands run with the server's full user privileges. Following the buran philosophy, the perimeter belongs to the client — gate tool calls with client-side permission prompts or allowlists (e.g. buran's `[permissions] policy`), and mount this server only in environments you would also hand an interactive shell. Do not expose it to untrusted agents without that layer.

## buran integration

Add to the project's `.mcp.json`:

```json
{
  "mcpServers": {
    "shell": { "command": "shell-mcp" }
  }
}
```

## License

MIT. See [LICENSE](../../LICENSE).
