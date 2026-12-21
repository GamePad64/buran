# ADR 0022: Binary consolidation — monolith `buran`, thin `buran-agent`

- Date: 2026-12-21
- Status: implemented 2026-12-21/22 (design settled with the owner in chat)
- Amends: the distribution story of ADR 0015/0016 (separate `buran-tui`,
  `buran-hub`, `buran-webui`, `shell-mcp` binaries); does NOT amend the
  architecture (MCP / ACP / hub dialect layers stay separate processes
  and protocols).

## Context

Five binaries accumulated: `buran`, `buran-tui`, `buran-hub`,
`buran-webui`, `shell-mcp`. Each has a distinct role, but deployment
onto a user machine means installing several files (the release
tarballs ship only `buran` + `buran-tui` — and the private-hub spawn
then fails, because the locator looks for `buran-hub` next to the
binary or on PATH). The owner's call: the project's own philosophy line
"one binary, zero runtime dependencies" (AGENTS.md) should be true in
the marketing sense — one file downloads, one chmod, everything works —
without giving up the two properties that motivated the split:

1. **The agent stays provably zero-built-in.** `serve` has no tools in
   code; fs/shell/fetch arrive only as MCP child processes. This is
   what lets `buran-agent` run in super-restricted environments (jailed
   users, containers without exec, chroots without /bin): the binary
   contains no shell stack at all.
2. **Heavy client code (ratatui, webui SPA) must not ride along in
   every hub-spawned agent child.**

## Decision

Two binaries in the standard bundle; one binary does it all.

### `buran` — the monolith (the one users download)

Busybox-style: one file, subcommands.

Owner-settled surface (each subcommand is THE product, no aliases of
convenience):

| Subcommand | Meaning | Today's equivalent |
|---|---|---|
| `buran agent --acp` | the ACP server (explicit; `--acp` names the dialect) | `buran serve` |
| `buran` (default, no args) | the TUI, attaching to a hub if one is found, else a private one | `bu-tui` |
| `buran hub` | the hub; a command aimed at systemd units / scripting | `buran-hub serve` |
| `buran hub attach` | stdio bridge for external ACP clients (Zed) | `buran-hub attach` |
| `buran webui` | the webui server | `buran-webui` |
| `buran tool shell` | shell MCP-over-stdio server as a subcommand | `shell-mcp` |
| `buran doctor` / `sessions` / `mcp list` / `subagents` | unchanged | — |

- The default subcommand is the TUI, NOT the agent: humans type
  `buran`; machines get told explicitly (`buran agent --acp` from hub
  units, `.mcp.json`, systemd). The old implicit `serve` default is
  retired.

  - Implementation note (Dec 2026): the default change applies to BOTH
    bins. The monolith's no-args default is the TUI; the thin bin's
    no-args default ALSO changed — it was an implicit `serve` before
    consolidation, and now dispatches like the monolith (TTY dispatch;
    non-TTY bails with "run `buran attach`" / the agent hint).

- `buran agent --acp` in the monolith runs the SAME code as `buran-agent`
  (one lib crate); the difference is what the *binary* links, not what
  the process does.
- `buran tool shell` is a separate PROCESS (the binary re-executes
  itself with the subcommand) — process-level tool isolation is
  unchanged: a `serve` process is still incapable of anything by
  itself; shell arrives as an MCP child. `.mcp.json` entry:
  `{"command": "buran", "args": ["tool", "shell"]}`.
- Child-process resolution rule (shared by `hub` and fallback paths):
  prefer `buran-agent` next to the current executable, then `buran
  serve` on PATH (re-exec of self), then error with the deploy hint.
  - Implementation note (fix round 1, Dec 2026): the two spawn sites
    differ DELIBERATELY. The locator's `spawn_private_hub` is
    exe-dir-candidates-first (it spawns a sibling binary from a known
    bundle layout, honoring a bundle whose dir is not on PATH). The
    hub's `default_agent_bin` is PATH-first: the `agent_bin` value is a
    PATH-resolved command string, and PATH stubs (tests) plus the
    user's installed agent must win over a same-target-dir sibling.
    Cross-referencing comments live at both sites.

### `buran-agent` — the thin server

- Only the ACP server, built from the zero-tool crate subset — tui /
  hub / webui / shell-mcp crates are NOT linked (a physically separate
  binary crate, not a feature gate — the isolation claim stays strict:
  "no byte of the shell stack in the binary").
- Roles: hub-spawned agent children (light), restricted environments
  (sandbox bundles ship `buran-agent` + a whitelist of external MCP
  servers; no monolith, no shell).

### `shell-mcp` — lib, no longer a release binary

- The crate survives as the independent implementation (own limit
  stack, proc table; usable by non-buran MCP clients from source), but
  the release ships it only linked into the monolith via `buran tool
  shell`.

### Tools and skills stay outside the agent by construction

- Tools are MCP children (tier-3 fallback: the bundled `buran tool
  shell`; the recommended tier-1/2 broker is act-toolserver via the
  `acts` stdio client — ADR 0023). The agent binary contains no tool
  code either way; the isolation story is unaffected by packaging.
- Skills are data on disk (`~/.agents/skills`, `<project>/.agents/
  skills`) read by the agent directly; no skill server until skills
  become live (remote sources, secrets, cross-agent sharing — see the
  native-skill-tool design). Extracting one now would be cost without
  an isolation contract (skills are text, not code execution).

### Release matrix

- Standard archive per target: `buran` + `buran-agent` (+ `bu` symlink
  → `buran`). One tarball, one unpack.
- webui builds keep the node SPA preprocessing on CI (rust-embed);
  a build without node yields a monolith whose `buran webui` says
  "built without webui" honestly. Recorded decision (review round,
  Dec 2026): the no-node fallback build is intentionally NOT added to
  release.yml — every GitHub-hosted runner has node, so the fallback
  would be dead code; `buran webui` still degrades honestly for local
  no-node builds.
- One-transition deprecation: `buran-tui` / `buran-hub` wrappers print
  "use `buran tui` / `buran hub`" and exec it, for one release cycle.

## Consequences

- Install story: one file (or two in the archive), zero runtime
  deps — the AGENTS.md philosophy line becomes literally true.
- ratatui/webui code stays out of agent children (they run
  `buran-agent`), so the memory concern about the monolith is void.
- The zero-built-in guarantee remains provable via `buran-agent`.
- Cargo: workspace crates (buran-core, buran-hub-client, …) unchanged;
  the monolith links the same libs the split binaries linked.
- Sizes (approx, raw): monolith ~30–35 MB (shared deps dedup), agent
  ~20 MB (as today's `buran`).

## Out of scope

- Any protocol/hub-dialect change; plugin distribution (MCP children
  were always external processes; runtime plugin downloads do not
  affect host packaging).

## Open questions

- None blocking. (Windows: `buran hub attach` proxying and symlink
  handling in the archive need the usual care; release.yml already
  ships .exe/zip variants.)
