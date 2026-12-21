# ADR 0023: act-toolserver as the recommended tool broker

- Date: 2026-12-21
- Status: accepted (direction settled with the owner in chat)
- Amends: AGENTS.md's "ACT as the recommended default … not a single
  code branch about ACT" — this ADR keeps that promise: the
  recommendation lives in docs, doctor flow, and example configs, with
  zero code branches in buran.
- Companion: ADR 0022 (binary consolidation) — this ADR defines the
  tool story AROUND the consolidated binaries.

## Context

buran's tool philosophy is "zero built-in tools; everything is an MCP
server". Today that means each project's `.mcp.json` wires N separate
MCP servers (shell, fs, fetch, …), each with its own config, consent
and audit story — repeated per agent (buran, Claude Code, Cursor,
Zed) on the same machine.

act-toolserver (sibling project, github.com/actcore/act-toolserver) is
the owner's local-first personal tool broker: one tool catalog per
machine, WASM components from actpkg.dev, OAuth credential brokering,
capability grants via native dialogs, one audit log. Its `acts` binary
is an MCP client to a running toolserver: `acts --toolset <name>`
speaks MCP over stdio and serves every tool in the chosen toolset.

Owner's direction (settled): act-toolserver will ALSO broker
privileged external MCP servers (shell, terminal, docker — things
that cannot live inside a WASM sandbox), owning their spawn, consent
and audit. Three tool tiers result.

## Decision

### The three tool tiers

| Tier | Runs as | Examples | Who grants/audits |
|---|---|---|---|
| 1. WASM components | sandboxed components via toolserver | fetch, parsers, scoped fs | toolserver (component sandbox) |
| 2. Brokered MCP servers | real processes, spawned/owned by toolserver | shell, terminal, docker | toolserver (consent dialogs, audit) |
| 3. Direct `.mcp.json` children | plain MCP processes per agent | `buran tool shell` on a fresh machine | the agent's own config |

Tier 3 is the fallback path, not the destination: it exists so a fresh
machine works with zero setup (the bundled `buran tool shell`), and
doctor's first-run flow recommends moving to the broker.

### buran's integration (config only, no code)

- The recommended `.mcp.json` entry is ONE line:
  `{"command": "acts", "args": ["--toolset", "<name>"]}` — the agent
  sees every tool in the toolset over a single MCP connection.
- `buran doctor` keeps its current flow: no configured MCP servers →
  offer ACT (config line, not code). With ADR 0023 the recommended
  offer becomes acts+toolset when a toolserver is on the machine;
  `buran tool shell` remains the bundled zero-dep fallback.
- Sandbox environments keep the strict story from ADR 0022:
  `buran-agent` ships no tools; the sandbox bundle whitelists external
  MCP servers explicitly (tier 3, no broker) — isolation is
  provable because the whitelist is the boundary.

### What this is NOT

- No buran code knows about ACT/toolserver (no detection, no branch).
- No protocol work: acts speaks standard MCP; buran's rmcp client
  consumes it like any other MCP server.
- buran does not spawn toolserver or acts; the user (or toolserver's
  own desktop integration) runs the broker. A dead toolserver makes
  acts fail loudly — the honest MCP-server-down story.

## Consequences

- One tool config per machine instead of N per agent; grants and audit
  become machine-wide.
- Symmetry with the hub: buran-hub brokers AGENTS (sessions), act-
  toolserver brokers TOOLS. Neither knows about the other; the user
  composes them.
- shell's isolation boundary stays at the process level, but its
  consent/audit move to toolserver — strictly better than N agents
  each running their own shell server.
- Skills remain data on disk (no skill server; see ADR 0022 note) —
  unaffected.

## Open questions

- Toolserver's `/mcp` Streamable HTTP endpoint (future scope on its
  side) could later let buran point at it directly without `acts`;
  irrelevant until it ships — the `acts` stdio client is the contract.
- Whether doctor should detect a running toolserver (socket probe) and
  phrase the offer differently — a UX decision for when the toolserver
  ships a stable machine-local discovery story.
