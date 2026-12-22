# buran

_Lightweight agent harness in Rust, in the style of Pi: an ACP agent with MCP tools. One binary, zero built-in tools._

**buran** is a headless ACP agent server with a separate TUI client. One process = one session. Named after the Buran shuttle (15.11.1988 — the first spacecraft to launch, complete its mission, and land fully autonomously).

[![CI](https://github.com/GamePad64/buran/actions/workflows/ci.yml/badge.svg)](https://github.com/GamePad64/buran/actions/workflows/ci.yml)

## Philosophy

1. **Minimalism in the style of Pi.** No built-in agent tools. Everything is external, via MCP. If a feature can be expressed as config or an MCP server, it does not go into harness code.
2. **One binary, zero runtime dependencies.** The user installs one file and everything works. No node/python needed for basic operation.
3. **Providers are config, not code.** OpenAI-compatible endpoints only. The difference between providers is `base_url`, `api_key`, and a model name.
4. **MCP is the plugin system.** All tools — including ACT, the recommended default tool layer — are external MCP servers over stdio. No WASM, no per-provider SDKs.

## Quickstart

## Binaries

Consolidated per ADR 0022: one monolith plus one thin agent server.

- **`buran`** (alias `bu`) — the monolith. Default (no args) is the TUI;
  subcommands: `buran agent --acp` (ACP server over stdio), `buran tui`,
  `buran attach --acp` (stdio bridge for external ACP clients, e.g. Zed),
  `buran hub`, `buran webui`, `buran tool shell`, `buran doctor`,
  `buran sessions`, `buran mcp list`, `buran subagents`.
- **`buran-agent`** — the thin agent-only server (`buran-agent --acp`),
  what hub children run; links no TUI/webui code.

Release archives contain `buran`, `buran-agent`, and the `bu` symlink.
Keep only ONE `buran-agent` on your `PATH`: the hub and the TUI resolve
agent children `PATH`-first, so a stale copy earlier on the path shadows
the fresh install (a pre-`--acp` binary breaks every spawned session).

## Quickstart

```bash
# Build (stable Rust, no runtime dependencies)
cargo install --path crates/buran        # the monolith (bu alias)

# Check your setup: provider, MCP servers, skills; offers ACT on first run
buran doctor

# Serve over ACP stdio (editors/clients speak ACP; the TUI drives it too)
buran agent --acp

# Or drive a session from the terminal
buran            # or: bu
```

## Configuration

Global config at `~/.config/buran/config.toml`; project-level `buran.config.toml` layers on top (lists concatenate; `[providers]`/`[models]` entries and `[roles]` fields are overridden per-key by the project file, ADR 0015). `BURAN_API_KEY` overrides any configured API key.

### Providers, models, roles (ADR 0015)

The LLM is configured as a small registry: **providers** are connection points, **models** are per-model parameter cards, **roles** pick which model serves which job. All endpoints are OpenAI-compatible.

```toml
# Connection points. A future `module` field will name a transport module.
[providers.main]
base_url = "https://openrouter.ai/api/v1"
api_key_env = "OPENROUTER_API_KEY"     # or api_key = "sk-..."

[providers.local]
base_url = "http://localhost:11434/v1"
api_key = "ollama"

# Model cards (optional — a card only adds parameters).
# Key is "<provider>/<model>"; unknown keys are a parse error.
[models."main/anthropic/claude-sonnet-5.5"]
context = "200k"                        # "128k"/"1m"/plain tokens
temperature = 0.2
max_tokens = 8192

[models."local/qwen3:0.6b"]
context = "32k"

# Roles. `session` is required for `buran serve`; utility roles are
# optional (unset = feature off, with the documented fallback).
[roles]
session       = "main/anthropic/claude-sonnet-5.5"
title         = "local/qwen3:0.6b"      # session titles; falls back to first-message truncation
summarizer    = "local/qwen3:0.6b"      # /compact summaries; falls back to the session model
command_guard = "local/qwen3guard"      # reserved: config surface only in v1
```

Clients can switch the session provider at runtime over ACP `providers/set` (UNSTABLE extension in agent-client-protocol 5.3); `providers/list` exposes the registry.

### Migrating to the registry (ADR 0015)

The single-`[provider]` shape and the inline `[compaction.summarizer]` / `[subagents.provider]` tables were removed. A config that still contains them fails to parse with an error pointing here. Port by hand:

- `[provider]` → `[providers.<name>]` (drop `name` and `model`; `context_window` becomes a `[models."<name>/<old-model>"]` card with `context`) plus `[roles] session = "<name>/<old-model>"`.
- `[compaction.summarizer]` → add its endpoint as a provider if new, then `[roles] summarizer = "<provider>/<model>"`.
- `[subagents.provider]` → `[subagents] model = "<provider>/<model>"`.

```toml
# ~/.config/buran/config.toml

# Optional: permission policy for MCP tool calls (default "ask")
[permissions]
policy = "ask"        # allow_all | deny_all | ask

# Optional: context compaction (ADR 0006). Auto is ON by default: after a
# turn, if the window estimate crosses context_window − reserve, the
# conversation is summarized and the next request carries summary + tail.
[compaction]
auto = true
reserve = 8192       # tokens kept under the window for replies + tools

# Optional: extra skill directories
skills_dirs = ["~/.buran/skills"]

# Optional: TUI appearance. `theme` is the slug of a ratcn preset name
# (lowercase, spaces/hyphens folded to underscores, e.g. `tokyo_night`,
# `catppuccin_mocha`); an unknown name is a startup error listing every
# valid slug. Unset selects the dark default.
[tui]
theme = "tokyo_night"
```

### MCP servers — `.mcp.json`

Project MCP servers use the de-facto standard `.mcp.json` format:

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/project"]
    }
  }
}
```

Global MCP servers go under `[[mcp_servers]]` in `config.toml` with the same `name`/`command`/`args` fields.

### AGENTS.md

Project instructions, read automatically (the way Claude Code reads CLAUDE.md). Every ancestor directory from the repo root down to the project may carry an `AGENTS.md`; layers concatenate root-first, nearest file last. The searched file names are configurable — to absorb Claude Code projects, add `CLAUDE.md`:

```toml
[agentsmd]
files = ["AGENTS.md", "CLAUDE.md"]
```

Symlinks resolve (a `CLAUDE.md -> AGENTS.md` twin loads once, at the nearest position); broken links are skipped; duplicate content is deduplicated, first occurrence wins.

### Skills

`SKILL.md` files with frontmatter (`name`, `description`); descriptions are injected into the system prompt, the body loads on demand when the model emits `<skill>Name</skill>`. Directory layout:

```
.buran/skills/
  greet/
    SKILL.md        # ---\nname: greet\ndescription: Say hello\n---\n...
```

### ACT — the recommended tool layer

On first run, `buran doctor` detects an empty MCP configuration and offers **ACT** (MCP-over-stdio) as the ready-made tool set — including its filesystem component, which is the way buran gets file tools (there is no bundled fs server; all tools are external, by design). The offer prints the ready-to-paste config line; the harness itself has no ACT-specific code.

**Trusting ACT fully (no prompts on either level).** Permissions exist on both levels: buran asks per tool call (`[permissions] policy`), and ACT asks at component spawn (its `ask` default). To grant everything:

```toml
# buran side — ~/.config/buran/config.toml or buran.config.toml
[permissions]
policy = "allow_all"
```

```toml
# ACT side — ~/.config/act/config.toml (read by act-cli automatically)
[policy."wasi:filesystem"]
mode = "allowlist"
allow = [{ path = "**", mode = "rw" }]
```

With both, `--allow fs` in `.mcp.json` becomes optional (the grant arrives from the profile). To narrow instead of open: `path = "/work/**"`, and buran's `[permissions] policy = "ask"` keeps per-call prompts.

## Hooks (v2.1)

User-configurable reactions to harness events — the logic lives entirely outside the binary (ADR 0012):

```toml
[hooks]
# Run after each tool result; a {"result": "..."} JSON response REWRITES
# what the model sees (the rtk pattern: compress tool output).
post_tool_use = "rtk hook post-tool"

# Observe-only: fires when a turn resolves, with the stop reason
# (bell/notify workflows).
on_turn_end = "my-bell"

timeout_secs = 10   # per-hook wall-clock cap
```

Contract: each hook is a shell command; the event JSON arrives on stdin, the hook's stdout carries its response. Fail-open everywhere — a hook that fails, times out, or emits garbage never breaks a turn (the original value passes through).

## Subagents (v2, opt-in — hub-backed, ADR 0019)

Delegate subtasks to parallel buran agents. The **session hub is the engine** (ADR 0019, superseding ADR 0011's process model): spawned subagents are ordinary hub sessions — visible live to TUI/webui subscribers and resurrectable from transcripts. The harness registers the facade as a plain MCP server; no harness code branch:

```json
{ "mcpServers": { "buran-subagents": { "command": "buran", "args": ["tool", "subagents", "--serve"] } } }

Bundled MCP servers are namespaced under `buran tool <name>`; the bare `buran subagents` form remains a hidden alias for existing configs.
```

```toml
[subagents]
enabled = true
max_children = 4
timeout_secs = 600
```

`buran subagents` (without `--serve`) prints the status view: whether the hub is running, whether `[subagents].enabled` is set, the live child list when the hub is reachable, and the registration snippet when disabled.

Known gap: a `--serve` facade process validates the caller and depth against the hub at attach, but its tool calls are refused with a clear error until the hub socket bridge routes them into the hub process — today the tools run only inside the hub.

Caller identity: the hub exports `BURAN_SESSION_ID=<hub session id>` into each spawned agent child's environment at spawn time; the facade process inherits it and the hub validates the claim against the registry. A facade registered outside a hub-spawned session must set that env var itself (`.mcp.json` `env` block) — the claim is a claim, not the authority.

The model gets four tools: **spawn** (start a child agent on a subtask, returns its hub session id immediately), **send** (prompt an existing live session; busy is the backpressure signal), **wait** (block until the session's current turn ends, returns its final text — a dead child resolves from its transcript), and **list** (the session registry mirror, with parentage). Depth ≤ 2 is enforced hub-side; a child's tool list honestly omits `spawn`. Child transcripts are marked `subagent_of` (the child stamps its own head at `session/new` from the `--subagent-of` flag the hub passes at spawn) and show as `[subagent]` in `buran sessions list`. Child permission requests route through the hub's broadcast to the parent's subscribers; `allow_all` remains the default policy — delegating over untrusted content (web pages, foreign repos) with subagents enabled is an accepted risk until the permission relay hardens.

## Sessions

Every conversation persists as an append-only **[ATIF v2.0](https://github.com/harbor-framework/harbor/pull/4134)** events document (`<uuidv7>.atif-e.jsonl`) in `~/.local/state/buran/sessions/` (filename order = chronological order; ADR 0007: the directory listing is the catalog — no index, no SQLite). The format is an open interchange spec (Agent Trajectory Interchange Format): turn traffic maps 1:1 onto `event` rows (steps, tool actions with colocated outputs, compaction boundaries, token metrics), buran-specific data lives under the `dev.buran.v1` extension namespace, and consolidated trajectories export for analysis tooling:

```sh
buran sessions list                 # newest first: id, started_at, title, cwd, forked_from
buran-tui --resume latest           # most recent session
buran-tui --fork <id>               # branch; the original is never touched
buran sessions rm <id>              # delete
buran sessions export <id> [out]    # consolidated .atif.jsonl (trajectories document)
```

Switching sessions live: **Ctrl-R** in buran-tui opens the session picker — sessions created in the current directory, newest first, titled by their first user message. `Enter` attaches via `loadSession`; the conversation replays into the view. Sessions from other directories are counted, not listed (they cannot be loaded here). A session's title is its first user message, whitespace-collapsed, capped at 80 characters.

Input keys: `Enter` submits; `Alt+Enter` inserts a newline (multi-line prompts). Word editing follows readline: `Ctrl+W`, `Alt+Backspace`, and `Ctrl+Backspace` kill the previous word; `Ctrl+K` kills to the end of the line. Type `/` for the slash-command menu.

Resume semantics: `serve` validates the id before the ACP channel opens; a client then attaches to the stored conversation via `session/loadSession` (cwd must match the session's recorded cwd), and the agent replays the stored conversation to the client as `session/update` notifications before the load response. A torn final line (crash mid-append) replays up to the last good line; unknown record types are skipped for forward compatibility.

Compaction: `/compact [instructions]` summarizes the older half of the conversation into a summary; the LLM window becomes summary + kept tail instead of the full history. **Auto-compaction is on by default** (ADR 0006): after a turn, when the window estimate crosses `context_window − reserve` (default window 128k, reserve 8k), the same compaction runs silently and the client sees a `[auto-compacted N messages]` note. Set `[compaction] auto = false` to require the manual command.

Summaries can use a cheaper model — the Aider pattern:

```toml
[compaction.summarizer]
base_url = "http://cheap.local/v1"
model = "cheap-model"
api_key_env = "CHEAP_KEY"
```

When a turn is cut by the provider's context limit (`finish_reason: length` with no tool calls — the model truncated mid-prose), buran recovers: one aggressive compaction (keeping 25% of the window) and one retry of the same prompt. A second cut is final — no recovery loops.

## Multi-session mode (opt-in)

```sh
buran-tui --multi
```

`--multi` runs many parallel sessions in one TUI (ADR 0015, FleetView style). The TUI spawns **one** `buran serve --listen 127.0.0.1:<port>` hub; every session is a new ACP connection to it (per-connection MCP isolation preserved). The hub lives and dies with the TUI — close the TUI, the hub and all sessions go with it. Single-session mode (no flag) is unchanged.

Two screens, switched by the top tab bar (`F2`) or `Esc`:

- **Overview** — all live sessions grouped by project (the directory each session runs in). Rows carry status badges: `●` streaming, `⏸` permission pending, `✓` turn done, `…` starting, `!` error.
- **Session** — the focused session's transcript; background text keeps buffering while you are elsewhere.

Keymap (Overview):

| Key | Action |
|---|---|
| `n` | New session: project path (prefilled with the TUI's cwd) + optional initial prompt; it starts in the background and Overview stays |
| `↑`/`↓` or `k`/`j` | move the cursor |
| `Space`/`Enter` | collapse/expand a project; Enter on a session focuses it |
| `r` | rename the session (Enter commits, Esc cancels) |
| `d` / `Del` | kill the session (Enter confirms, Esc cancels) |
| `q` / `F10` | quit |

Background sessions that ask for permission get the `⏸` badge — Enter the session to review the request. A hub-side rejection (e.g. an unwritable cwd) surfaces as an `!` error row, not a dropped attempt.

## ACP contract

`buran serve` speaks ACP over stdio (`initialize` → `newSession` → `prompt` → streamed `session/update`, with `session/request_permission` for tool calls). Clients declare their capabilities at `initialize`; a client without fs capability simply gets a catalog without fs tools — honest degradation, no crash, no bundled fallback.

The client may call only `initialize / newSession / loadSession / prompt / stop / setSessionMode / setSessionModel`. Filesystem and terminal access live on the client side; the LLM loop and tool execution live on the agent side.

## Transports: stdio (default), HTTP, socket

- **stdio** is the default and the seam `buran-tui`, Zed, and `ssh host -- buran serve` use.
- **HTTP**: `buran serve --listen 127.0.0.1:8080` serves ACP over HTTP/1.1 + WebSocket on `/acp` (plus `GET /health`) via the official [`agent-client-protocol-http`](https://crates.io/crates/agent-client-protocol-http) stack — one connection per ACP session, each with its own MCP children (ADR 0010). Works natively on Windows, macOS, Linux. HTTP/2 is a deliberate later amendment; TLS and auth beyond loopback belong to the reverse proxy in front (caddy/nginx), not to buran.
- **Unix socket / TCP without HTTP**: stdio is transport-agnostic, so `socat UNIX-LISTEN:buran.sock,fork EXEC:buran serve` (or `TCP-LISTEN:...`) fronts it with zero code — the Unix recipe; Windows has `--listen` instead.

## Hub: one session, many clients

The hub (`buran hub`; the standalone `buran-hub` binary is a deprecated wrapper) is the session hub (ADR 0015): it owns every `buran serve` agent process and multiplexes the TUI, the WebUI, and Zed onto shared live sessions. Clients connect over a unix socket; the hub fans `session/update` out to every subscriber, admits one prompt per session at a time (a second concurrent prompt gets `-32000 session busy`), and resolves permission questions first-reply-wins — the first subscriber to answer decides, every other dialog closes via a `_buran/permissionResolved` notification.

```bash
# The hub and webui live in the monolith since ADR 0022; the standalone
# buran-hub/buran-webui binaries are deprecated one-cycle wrappers.
buran hub install                            # write + start the systemd user unit
systemctl --user status buran-hub            # long-lived hub with a live hub.json
```

On startup the hub writes `~/.local/state/buran/hub.json` (`{socket, pid, version, started_at}`) and removes it on clean exit; the locator treats a record whose pid is dead as absent, and clients fall back to spawning a private hub (no systemd needed — `buran-tui` works anywhere).

`buran-hub serve --connectome` also announces the hub as a connectome link and prints a QR code of that link to stderr (never stdout). Scan it to attach a remote client. The QR carries a per-start bearer secret (`k`) that is not in the discovery announce, so browsing mDNS is not enough to attach. An inbound session from a peer that is not in `~/.local/state/buran/known_peers.json` is closed before the dialect handshake unless it presents that secret; a successful first contact is recorded there (mode 0600). A phone or `zbarimg` can decode the QR — that check is manual, not CI. If connectome cannot start, the unix socket still comes up and no QR is printed.

### Remote hub over connectome (QR workflow)

The connectome path (ADR 0016) lets a client on another machine — or a phone driving the WebUI — attach to your hub over QUIC without any tunnel. First contact is by link only: the discovery announce never admits anyone, because it carries no secret.

```text
machine A (hub)                              machine B (client)
─────────────────                            ──────────────────
buran-hub serve --connectome
  → prints buran://hub?i=…&k=… QR to stderr
          │  scan (phone camera / zbarimg)   │
          └──────────────────────────────────►buran-tui --hub 'buran://hub?i=…&k=…'
                                              or: buran-webui --hub 'buran://hub?…'
                                              → the hub's sessions appear
```

Both clients take the link as their `--hub` value (`buran-tui --hub 'buran://…'`, `buran-webui --hub 'buran://…'`) — the locator recognizes the scheme and dials connectome instead of a socket. On the client side, scanned sessions behave exactly like local ones: streamed text, prompts, approve/deny.

Security model, in one line each:

- The announce is public (crypto-id, address, name); the bearer secret `k` travels only inside the QR link. First contact must echo the scanned link verbatim (constant-time compare) or the socket closes before any handshake.
- `k` rotates at hub start — a QR from yesterday's run is dead.
- Successful first contacts are pinned in `known_peers.json`; after that the secret is not needed again (until the hub restarts with a new one).
- Relayed dials are not supported in v1: a connectome relay surfaces as "hub unreachable" — direct reachability (LAN, mDNS, hole-punched QUIC) is the assumption.

**Zed cannot dial connectome.** Zed speaks stdio ACP only, and `buran-hub attach` bridges stdio to the *local unix socket*; it has no `buran://` dialer. The remote path for Zed remains an ssh tunnel to the hub host (`ssh -L` the socket path, then run `buran-hub attach` there), or drive the remote hub with `buran-tui`/`buran-webui`, which do speak the link.

**Manual cross-host scenario** (the DoD check for this path; run it on two machines, or two network namespaces on one):

1. On the hub host: `buran-hub serve --connectome`. *Expected*: the unix socket comes up, and a QR encoding `buran://hub?i=<68 hex>&v4=<addr>&dn=buran-hub&k=<secret>&v=1` prints on stderr. Decode it (`zbarimg --qr` or a phone) and copy the plain-text link.
2. On the client host: `buran-tui --hub '<link>'`. *Expected*: the TUI starts with the hub's session list; provenance is the remote hub, not a locally spawned one.
3. Prompt from the TUI. *Expected*: streamed `session/update` text renders as on a local hub.
4. Trigger a tool call that needs approval. *Expected*: the permission dialog appears on the client; Approve runs the tool, Deny returns the refusal to the model.
5. Restart the hub (same seed) and re-dial with the *old* link. *Expected*: rejection — `k` rotated at restart; scan the fresh QR.
6. Dial with a tampered link (flip one hex char in `k`). *Expected*: the hub closes the connection before the dialect handshake; nothing is recorded in `known_peers.json`.

**Sharing a session live.** Start `buran-tui` twice: both attach to the same hub, and both see the identical `session/update` stream. Approving a tool call in one closes the permission dialog in the other. If the agent process dies (crash, OOM kill), the registry entry flips to `Dead` and `session/load` spawns a fresh `buran serve --resume <id>` — the conversation replays from the ATIF transcript into every attached client.

**Zed (or any stdio ACP client).** `buran-hub attach` is a stdio ↔ unix-socket bridge; point Zed's custom ACP agent at it:

```json
{
  "agent": {
    "buran": {
      "command": "buran-hub",
      "args": ["attach"]
    }
  }
}
```

Zed's `initialize` capabilities flow through the bridge into the hub's delegator: when the agent asks `fs/read_text_file`, the hub forwards the request to Zed (the session owner) or the longest-connected capable subscriber, falling back to the agent's bundled fs MCP server when no capable client is attached (ADR 0005).

**WebUI.** `buran-webui --listen 127.0.0.1:8090` serves the Svelte SPA (embedded at build time, `npm run build` before `cargo build`) with the dashboard, a live transcript, prompts, and approve/deny — all against the same hub. Browser-side fs requests are path-restricted to the session cwd; non-loopback binds without `--web-token` auto-generate a token.

## HTTP: hclient

All outbound HTTP goes through [hclient](https://github.com/GamePad64/hclient) — sans-io at the core, native transport (tokio + rustls), its own SSE decoding for streaming responses, and `hclient-mock` for tests. No reqwest, no hand-rolled SSE, no provider SDKs. The `--listen` server side is the official ACP HTTP transport crate, not a buran-built stack.

## Shell tools: shell-mcp

For shell execution, the recommended tool layer is [shell-mcp](crates/shell-mcp/README.md) — an external MCP server (like every buran tool) with four tools: `run_command`, `write_stdin`, `check_status`, `kill`. It keeps long-running commands queryable and applies no sandboxing; the perimeter stays client-side, so pair it with `[permissions] policy`:

```json
{
  "mcpServers": {
    "shell": { "command": "shell-mcp" }
  }
}
```

## License

MIT. See [LICENSE](LICENSE).

### Working directory

The session's working directory is the first line of every system prompt:

```
Working directory: /path/to/project
Tool calls and relative paths resolve against this directory.
```

The directory is the one the client declares at `newSession`/`loadSession` (`req.cwd`), not wherever `buran serve` was launched — so sessions in different directories each announce their own. ACP requires `loadSession` in the session's original directory (cwd mismatch is rejected), keeping the injected cwd and the transcript head consistent.
