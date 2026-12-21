# Binary consolidation (ADR 0022) — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Implement ADR 0022's surface: monolith `buran` (default = TUI; `attach --acp`, `serve --acp`, `hub`, `webui`, `tool shell`, doctor/sessions/mcp/subagents) + thin `buran-agent`; the split binaries (`buran-tui`, `buran-hub`, `buran-webui`, `shell-mcp` bins) retire after a one-cycle deprecation.

**Architecture:** No protocol changes. The monolith's subcommands re-execute/re-export existing lib code: `buran` crate already is the agent lib (`acp`, `run`, …); `buran-tui` is a lib (`multi`, `ui`, `manager`) that already depends on `buran`; `buran-hub`/`buran-webui` are crates with main.rs thin over pub libs. The monolith gains a new CLI dispatch in `crates/buran/src/main.rs` (feature-gated client modules so the THIN `buran-agent` bin stays zero-tool: it is a second `[[bin]]` in the `buran` crate built from a separate main that excludes tui/hub/webui/shell code paths — verify with a link-map/size check that agent bin does not pull ratatui).

**Tech Stack:** Rust 2024, clap derive, cargo features; release.yml (GitHub Actions, cargo-zigbuild musl matrix).

**Spec:** ADR `docs/adr/0022-binary-consolidation.md` (authoritative, incl. the owner-settled surface table)

## Global Constraints

- Gate: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo nextest run` (nextest, NOT cargo test).
- American English; conventional commits.
- Zero protocol changes (hub dialect, ACP, ATIF untouched).
- `buran-agent` binary must contain NO ratatui/webui/shell code: verified by a build-size comparison test or `#[cfg]`-audit step in CI (task 2 deliverable).
- Default surface per ADR: `buran` no-args = TUI; `buran agent`/`serve` WITHOUT `--acp` is NOT a thing — the ACP server subcommand is `buran serve --acp`… (ADR table says `buran agent --acp`; final settled name: subcommand `serve` keeps its existing flags and gains `--acp` as a REQUIRED-visible dialect flag; `agent` is an alias subcommand pointing to the same handler). Deprecation wrappers for `buran-tui`/`buran-hub`/`buran-webui`/`shell-mcp` print a hint and exec the monolith; remove next cycle.
- Existing tests keep passing; TUI render suites unchanged.

## Review Focus

1. **Thin-bin purity:** `buran-agent` must not link ratatui/webui/shell-mcp. Test/verify: build both bins, compare size + `symbols`/`nm` grep for `ratatui` in buran-agent (task 2).
2. **TTY dispatch correctness:** `buran` no-args in a pipe (non-TTY stdin/stdout) must NOT try to render a TUI — it must pick the attach bridge; in a TTY it must pick the TUI. Deterministic detection via `std::io::IsTerminal` on BOTH stdin and stdout; explicit subcommands always win. (task 3 test with a piped child).
3. **Legacy flag parity:** `buran serve --acp` must carry EVERY flag today's `buran serve` has (listen, resume, fork, etc.) — moved, not rewritten; clap conflict rules preserved. (task 3, extend the existing clap-grammar tests).
4. **attach bridge parity:** `buran attach --acp` must behave exactly like `buran-hub attach` (initialize interception, EOF detach, exit 0, stderr-only logs). (task 4, port the attach tests or run the existing ones against the new entry).
5. **Hub child resolver:** hub-spawned children resolve `buran-agent` next to the current exe first, then `buran serve` on PATH/self-re-exec; `.mcp.json`-style tool children for `buran tool shell` re-exec SELF. No lookup of retired names anywhere in production paths (retired names only in deprecation wrappers). (task 5).

---

### Task 1: TUI lib consolidation into the monolith

**Files:**
- Create: `crates/buran/src/bin/buran.rs` (new monolith main; the old `src/main.rs` becomes the thin agent main)
- Modify: `crates/buran/Cargo.toml` (add `[[bin]] buran-agent` path `src/bin/agent.rs` — wait, direction: `[[bin]] buran` → `src/bin/buran.rs`; `[[bin]] buran-agent` → `src/bin/agent.rs`; move lib-heavy main code into `crates/buran/src/bin/` support modules)
- Modify: `crates/buran-tui/Cargo.toml` + `src/lib.rs` (strip `cli.rs`/main wiring; the crate becomes a pure lib: `multi`, `ui`, `manager`, `acp_client`, `hub`, `sessions`, …)
- Modify: `crates/buran-tui/src/cli.rs` → move `Cli` parsing into the monolith's tui subcommand (flags identical)

**Interfaces:**
- Consumes: `buran_tui::multi::run_multi(terminal, &Cli, theme)` (existing), `buran_tui::theme::resolve_theme`, `buran_core::config::Config::load`.
- Produces: `buran` monolith with subcommand `tui` semantics = today's `bu-tui`; `crates/buran-tui` has no `[[bin]]` (lib only, tests keep working against the lib).

- [ ] **Step 1: failing test** — `crates/buran/tests/cli_grammar.rs`: parse `buran` argv `[tui, --resume]` → `resume == Some("latest")`; `[tui, --hub, /p]` → hub path; `[tui]` → agent "buran serve" default unchanged.
- [ ] **Step 2:** implement: move `Cli` from buran-tui/cli.rs into `crates/buran/src/cli/tui.rs` (clap `#[command(flatten)]`-able), re-export nothing; buran-tui keeps lib code, its `run_multi` signature unchanged. Delete `crates/buran-tui/src/main.rs` and the crate's `[[bin]]`.
- [ ] **Step 3:** monolith main: `enum Command { Tui(TuiArgs), … }` + default `None` → TTY-dispatch stub returning an error "attach not wired yet (task 4)" so tests fail loudly, not silently.
- [ ] **Step 4:** gate; commit `refactor!(tui): buran-tui becomes a lib; monolith gains tui subcommand`.

### Task 2: `buran-agent` thin bin + thin-bin purity proof

**Files:**
- Create: `crates/buran/src/bin/agent.rs` (thin main = today's `serve`-only dispatch: parse the serve flags, run `buran::run::serve`)
- Modify: `crates/buran/Cargo.toml` (two `[[bin]]`s: `buran` → `src/bin/buran.rs`, `buran-agent` → `src/bin/agent.rs`; client deps (ratatui, buran-tui, buran-hub, buran-webui, shell-mcp) become OPTIONAL features `client-full` on the buran crate; the lib modules `tui_dispatch`, `hub_dispatch`, `webui_dispatch`, `tool_shell` are `#[cfg(feature = "client-full")]`)
- Modify: `crates/buran-hub`, `crates/buran-webui`, `crates/shell-mcp` Cargo.tomls: `[lib]`-ify main logic (they already have lib.rs; move main.rs bodies into `pub fn run_*` in lib, keep deprecated thin bins this cycle)

**Interfaces:**
- Produces: `cargo build -p buran --bin buran-agent --no-default-features` compiles WITHOUT ratatui/hub/webui/shell deps in the graph; `cargo build -p buran --bin buran --features client-full` = the monolith. Workspace default features keep everything green.

- [ ] **Step 1:** failing test = a `crates/buran/tests/agent_purity.rs` shell-out: `cargo build -p buran --bin buran-agent --no-default-features` (env-gated: skipped when cargo/target unavailable), then `nm`/`strings` the artifact asserting no `ratatui`/`shell_mcp` symbols — simplest robust check: artifact size < 25 MB and grep -c ratatui == 0 in `strings`.
- [ ] **Step 2:** implement the feature split + agent.rs main; move today's `src/main.rs` serve dispatch verbatim into agent.rs.
- [ ] **Step 3:** gate (workspace builds with `client-full` default ON via workspace feature so clippy/nextest see all code); commit `feat: thin buran-agent bin; client-full feature gates the monolith`.

### Task 3: Monolith surface: default dispatch + `serve --acp` + parity

**Files:**
- Modify: `crates/buran/src/bin/buran.rs` (dispatch: no-args → TTY? tui : attach; `serve` gains `--acp` dialect flag required-visible: `serve --acp` = agent; bare `serve` → deprecation hint on stderr + behave as `--acp` for one cycle)
- Modify: `crates/buran/src/cli/*.rs`
- Test: extend `crates/buran/tests/cli_grammar.rs`

**Interfaces:**
- Consumes: `buran::run::serve` (existing), `buran_tui::multi::run_multi` (Task 1), attach wired in Task 4 (stub until then: no-args non-TTY errors with "attach: task 4").
- Produces: `buran serve --acp` ≡ today's `buran serve` (all flags moved verbatim); `buran agent --acp` alias → same handler (ADR keeps the alias; Review Focus 3 checks the full flag list).

- [ ] **Step 1:** failing grammar tests: `["serve", "--acp", "--listen", "127.0.0.1:0"]` parses; `["serve"]` parses with a deprecation-warning flag recorded (Serde default) — behavior stays acp; `["agent", "--acp"]` parses equal to serve; every flag from today's `Command::Serve` present (write the list explicitly in the test from crates/buran/src/main.rs:15-55).
- [ ] **Step 2:** implement dispatch + move `Command::Serve`'s arms; keep `Command::Doctor/Subagents/Mcp/Sessions` untouched.
- [ ] **Step 3:** TTY dispatch: `use std::io::IsTerminal; let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();` — pipe a child in the test (`Command::new(bin).stdin(Stdio::piped())`) asserting the non-TTY branch logs "attach" to stderr (stub message until Task 4).
- [ ] **Step 4:** gate; commit `feat!: monolith surface: default TTY dispatch, serve --acp, agent alias`.

### Task 4: `attach --acp` bridge in the monolith

**Files:**
- Modify: `crates/buran/src/bin/buran.rs` + `crates/buran/src/cli/attach.rs` + `crates/buran/src/attach_dispatch.rs` (`#[cfg(feature = "client-full")]`)
- Modify: `crates/buran-hub/src/attach.rs` → expose `pub async fn run` (already exists — verify) and reuse from the monolith (`buran-hub` dep goes under `client-full`)
- Test: port/keep `crates/buran-hub/tests/*attach*` — add a monolith-level test spawning `buran attach --acp` against a scripted socket (reuse the hub tests' fixture)

**Interfaces:**
- Consumes: `buran_hub::attach::run(socket)` — the stdio↔socket bridge.
- Produces: `buran attach --acp [--socket <path>]` ≡ `buran-hub attach`.

- [ ] **Step 1:** failing test at monolith level (spawn the bin, feed `initialize` line on stdin, assert the framed bytes reach the scripted hub socket and the reply comes back verbatim).
- [ ] **Step 2:** wire `attach --acp` → `buran_hub::attach::run`; no-args non-TTY default resolves to attach with locator defaults.
- [ ] **Step 3:** gate; commit `feat: attach --acp stdio bridge in the monolith`.

### Task 5: hub/webui/tool-shell subcommands + child resolver

**Files:**
- Modify: `crates/buran/src/bin/buran.rs` (subcommands `hub` (serve|attach deprecated alias→attach --acp), `webui`, `tool shell`)
- Modify: `crates/buran-hub-client/src/locator.rs` `spawn_private_hub`: resolve `buran-agent` next to current_exe BEFORE the `buran-hub`-next-to-exe/PATH fallback (ADR child rule); the spawned args become `serve --acp --socket <path>` per the new surface — keep a compat shim: try `serve --acp --socket`, on `UnknownArgument`-shaped failure retry legacy `serve --socket` (guards version skew between hub and agent binaries on one machine).
- Modify: `crates/buran-tui/src/hub.rs` `HubProcess::spawn` default agent: `"buran serve --acp"`-resolution via the same next-to-exe rule (prefer `buran-agent` binary next to exe; the `--agent` CLI default string stays user-overridable).
- Modify: `crates/shell-mcp` lib: expose `pub async fn run` (from main.rs); monolith `tool shell` re-execs `current_exe() ["tool", "shell"]` — no, per ADR it calls the lib in-process (subcommand IS the server process; no re-exec needed).
- Modify: `crates/buran-hub/src/install.rs` systemd unit: `ExecStart=` becomes `buran hub` (if the unit embeds the bin name).
- Test: resolver unit tests (fake exe dir with/without buran-agent present), tool-shell MCP handshake test over stdio against `buran tool shell` (reuse shell-mcp's existing handshake tests, re-pointed).

**Interfaces:**
- Produces: `buran hub [serve] [--socket] [--connectome]`, `buran webui <flags>`, `buran tool shell [flags]` ≡ shell-mcp; resolver order: `buran-agent` next-to-exe → self re-exec `serve --acp`.

- [ ] **Step 1:** failing resolver tests + tool-shell handshake test through the monolith bin.
- [ ] **Step 2:** implement; keep `buran-hub`/`buran-webui`/`shell-mcp` bins as deprecated wrappers printing "use `buran hub`/`buran webui`/`buran tool shell`" then exec'ing the monolith.
- [ ] **Step 3:** gate; commit `feat: hub/webui/tool-shell subcommands; agent-first child resolver`.

### Task 6: Release matrix + docs

**Files:**
- Modify: `.github/workflows/release.yml` — package `buran` + `buran-agent` (+ `bu` symlink; Windows: `buran-agent.exe` copy, no symlink) + deprecated wrappers; webui target keeps node SPA step (webui stays in the monolith build where node exists; the no-node fallback build sets `--no-default-features` minus webui and `buran webui` prints the honest error).
- Modify: `AGENTS.md` (bin names + subcommand surface line), `README.md` install section, `crates/buran-hub/src/main.rs` + `crates/buran-tui`/`shell-mcp`/`buran-webui` bin doc-comments (deprecation note).
- Modify: `docs/adr/0022-binary-consolidation.md` status → implemented.

**Interfaces:** none new.

- [ ] **Step 1:** release.yml edit + a local dry-run of the packaging script section (bash the for-loop against target/release).
- [ ] **Step 2:** docs edits (verify AGENTS.md claims match reality: `bu` alias, default TUI, serve --acp).
- [ ] **Step 3:** full gate; commit `chore(release): consolidated binaries in archives; docs`.

## Self-Review notes (recorded)

- Spec coverage: surface table → T3/T4/T5; thin agent → T2; resolver → T5; release → T6; TUI default → T1/T3; attach → T4. Webui subcommand → T5 (lib already exists), no-node fallback → T6.
- Type consistency: `run_multi(terminal, &Cli, theme)` survives unchanged; `Cli` moves crates (T1) and grows `--acp` in serve only (T3).
- Review Focus: 1→T2 purity test; 2→T3 piped-child test; 3→T3 grammar list; 4→T4 bridge test; 5→T5 resolver tests.
- Known risk: feature-unification across workspace (connectome optional deps under --no-default-features, ADR 0016 comment in buran-tui Cargo.toml) — T2 must keep `default-features = false` discipline; reviewer checks `cargo tree -p buran --no-default-features` output.
