# Provider/Model Registry Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the single `[provider]` config with a provider/model registry (`[providers]` + `[models]` cards + `[roles]`), wire utility roles (title, summarizer, command_guard), and implement ACP `providers/list`/`providers/set` for runtime model switching.

**Architecture:** Config layer gains three tables parsed into a registry; roles resolve to `ResolvedModel` at load time so consumers never re-resolve. The LLM loop and compaction take per-role `LlmClient`s. ACP switching swaps the session's `LlmClient` behind the existing handler machinery.

**Tech Stack:** Rust 2024, serde/toml, existing `LlmClient` (hclient), `agent-client-protocol` 5.3 (`providers/list`, `providers/set` — UNSTABLE extension).

**Spec:** `docs/adr/0015-provider-model-registry.md`

## Global Constraints

- No per-provider code branches: providers differ only by config (spec philosophy №3).
- `serve` never writes to stdout except the ACP JSON-RPC channel.
- `cargo clippy -- -D warnings` and `cargo fmt --check` must pass at every commit.
- HTTP only through hclient; tests use `hclient-mock`, no real HTTP servers.
- Manual migration: no compat shims — old sections fail with a targeted error naming README §"Migrating to the registry".
- American English, conventional commits.

## Review Focus

1. A role referencing a misspelled provider name must fail **at startup** with the file path and key in the error — not silently at first call.
2. A model card with an unknown parameter key must be a parse error (fixed key set), not silently ignored.
3. Unset utility role (`title`/`summarizer`/`command_guard`) must mean feature-off with the documented fallback (title → `session_title` truncation; summarizer → session model; guard → standard permission flow) — nothing may panic or warn-as-error.
4. `providers/set` with an unknown provider id must return a JSON-RPC error, not switch to a default.
5. Config merge global→project: a project config overriding one `[roles]` field must not erase the other roles configured globally.

---

### Task 1: Registry config types and parsing

**Files:**
- Modify: `crates/buran/src/config.rs`
- Test: `crates/buran/src/config.rs` (unit `mod tests`) — follow the file's existing inline-test pattern

**Interfaces:**
- Produces:
  - `pub struct ProviderToml { base_url: Option<String>, api_key: Option<String>, api_key_env: Option<String>, module: Option<String> }`
  - `pub struct ModelCardToml { context: Option<String>, temperature: Option<f64>, max_tokens: Option<u32>, top_p: Option<f64> }` (serde `deny_unknown_fields` — unknown key = parse error)
  - `pub struct RolesToml { session: Option<String>, title: Option<String>, summarizer: Option<String>, command_guard: Option<String> }`
  - `pub struct ResolvedModel { pub provider: String, pub model: String, pub base_url: String, pub api_key: ApiKey, pub context_window: Option<usize>, pub temperature: Option<f64>, pub max_tokens: Option<u32>, pub top_p: Option<f64> }`
  - `pub fn parse_context(s: &str) -> Option<usize>` — `"128k"` → `131072`, `"1m"` → `1048576`, plain digits = tokens; `None` on garbage.
  - `ConfigFile` gains `providers: Option<BTreeMap<String, ProviderToml>>`, `models: Option<BTreeMap<String, ModelCardToml>>`, `roles: Option<RolesToml>`; **removes** `provider: ProviderToml`. Presence of the legacy `provider` key must produce a parse error: to catch it explicitly, add `provider: Option<toml::Value>` back-field and error on `Some` with message `"[provider] was replaced by [providers]/[models]/[roles] in ADR 0015 — see README 'Migrating to the registry'"`. Same treatment for `compaction.summarizer` and `subagents.provider` (change those TOML structs to reject the inline form: `CompactionToml.summarizer: Option<toml::Value>` → error on `Some`; `SubagentsToml.provider` → same, and add `subagents.model: Option<String>`).

- [ ] **Step 1: Write failing tests** — in `config.rs` tests module:
  - `registry_parses_full_shape`: TOML with `[providers.a]`, `[providers.b]`, two `[models."a/x"]` cards (one with `context = "128k"`, `temperature`), `[roles]` with all four fields → `ConfigFile` fields populated, `parse_context("128k") == Some(131072)`, `parse_context("1m") == Some(1_048_576)`, `parse_context("200000") == Some(200_000)`, `parse_context("abc") == None`.
  - `model_card_unknown_key_is_parse_error`: card with `foo = 1` → `toml::from_str::<ConfigFile>` errors.
  - `legacy_provider_key_is_targeted_error`: config containing `[provider]` → error text contains `"ADR 0015"` and `"Migrating to the registry"`.
  - `legacy_inline_summarizer_is_targeted_error`: `[compaction.summarizer]` inline → same assertion.
- [ ] **Step 2:** `cargo test -p buran config` → new tests FAIL (fields don't exist).
- [ ] **Step 3:** Implement the TOML structs, `parse_context`, legacy-key detection, and remove `provider: ProviderToml` from `ConfigFile`. NOTE: do not yet remove `Config.provider` construction — loader will temporarily build `Config` from the registry in Task 2; to keep the crate compiling in this task, keep `ConfigFile` changes only and let existing loader code compile untouched (it reads `file.provider`, which no longer exists → that breaks). Acceptable compromise: in this same task, change the loader minimally to read the new tables into new local structs and construct `Config.provider` from `roles.session` (full resolution logic lands in Task 2). The task ends with the whole workspace `cargo build` green.
- [ ] **Step 4:** `cargo test -p buran` PASS, `cargo clippy -- -D warnings` clean.
- [ ] **Step 5:** `git commit -m "feat(config): [providers]/[models]/[roles] registry types with legacy-key errors"`

### Task 2: Loader resolution, merge, validation

**Files:**
- Modify: `crates/buran/src/config.rs` (loader `load_with_env`, new `resolve` helpers)
- Test: `crates/buran/src/config.rs` tests; `crates/buran/tests/config.rs`

**Interfaces:**
- Consumes: Task 1 structs.
- Produces:
  - `Config` fields replaced: `pub provider: Option<ProviderConfig>` → `pub providers: BTreeMap<String, ProviderConfig>`, `pub roles: RolesConfig` where `pub struct RolesConfig { pub session: Option<ResolvedModel>, pub title: Option<ResolvedModel>, pub summarizer: Option<ResolvedModel>, pub command_guard: Option<ResolvedModel> }`.
  - `pub fn resolve_role(providers: &BTreeMap<String, ProviderToml>, models: &BTreeMap<String, ModelCardToml>, role_ref: &str, env: &impl Env) -> Result<ResolvedModel, ConfigError>` — splits on the first `/`; provider part must exist (error names the file and the `[roles]` key); card optional.
  - Merge (global → project): `[providers]`/`[models]` per-key (project wins whole entry), `[roles]` per-field (project `Some` overrides, `None` keeps global).
  - `BURAN_API_KEY` env override applies to **every** provider (same rule as today).
  - `[subagents].model` resolves to `ResolvedModel` stored on `SubagentsConfig.model: Option<ResolvedModel>`.
- [ ] **Step 1: failing tests** in `crates/buran/tests/config.rs`:
  - `roles_session_resolves_with_card` — global config with provider+card+role → `config.roles.session` has base_url/model/context_window/temperature from card.
  - `role_unknown_provider_is_loud_error` — role = `"missing/m"` → `ConfigError` whose message contains `"roles"` and `"missing"`.
  - `project_overrides_one_role_keeps_others` — global sets `title` + `summarizer`, project sets only `summarizer` → title kept, summarizer from project.
  - `project_provider_entry_wins_whole` — same provider name in both files → project's base_url.
  - `buran_api_key_overrides_all_providers`.
- [ ] **Step 2:** run, FAIL.
- [ ] **Step 3:** implement merge + `resolve_role` + rewrite `load_with_env` construction; delete `merge_provider` and the old `provider_toml` plumbing. Update `SubagentsConfig` to `model: Option<ResolvedModel>` (loader resolves it).
- [ ] **Step 4:** `cargo test -p buran` PASS; grep the repo for `config.provider` / `\.provider\b` and fix all consumers (run.rs, acp/server.rs, doctor.rs use sites — each becomes `config.roles.session` or `config.providers[...]`).
- [ ] **Step 5:** `git commit -m "feat(config): registry resolution with global/project merge and loud role validation"`

### Task 3: Per-role LlmClients — summarizer role wired

**Files:**
- Modify: `crates/buran/src/compact/mod.rs`, `crates/buran/src/compact/summarizer.rs`, `crates/buran/src/acp/server.rs` (construction site), `crates/buran/src/run.rs`
- Test: `crates/buran/src/compact/summarizer.rs` tests

**Interfaces:**
- Consumes: `Config.roles.summarizer: Option<ResolvedModel>`.
- Produces: `BuiltinSummarizer::with_model(model: ResolvedModel, env) -> Self` builds its own `LlmClient` (via `LlmClient::new(&ProviderConfig::from(resolved))`) when a summarizer role is configured; `new(llm)` stays for the session-model fallback. Construction site picks `with_model` if `roles.summarizer.is_some()`, else `new(session_client)`.
- [ ] **Step 1:** failing test: `BuiltinSummarizer::with_model` uses the configured model name in its request (`model_name()` returns the role model, not the session model) — construct with a `ResolvedModel` pointing at a test base_url, assert `model_name()`.
- [ ] **Step 2:** FAIL (`with_model` undefined).
- [ ] **Step 3:** implement `with_model` + `impl From<&ResolvedModel> for ProviderConfig` (name = `format!("{}/{}", provider, model)`); update the construction site in `acp/server.rs` to honor `roles.summarizer`.
- [ ] **Step 4:** tests PASS, clippy clean.
- [ ] **Step 5:** `git commit -m "feat(compact): summarizer role uses its own configured model (ADR 0015)"`

### Task 4: Title role

**Files:**
- Create: `crates/buran/src/title.rs`
- Modify: `crates/buran/src/acp/server.rs` (call after first user turn), `crates/buran/src/lib.rs` (module decl)
- Test: `crates/buran/src/title.rs` unit tests

**Interfaces:**
- Consumes: `Config.roles.title: Option<ResolvedModel>`; `buran_core::session::{session_title, TITLE_MAX_CHARS}`.
- Produces:
  - `pub async fn generate_title(model: &ResolvedModel, first_user_message: &str, env: &impl Env) -> anyhow::Result<String>` — one non-streaming-shape call (reuse `LlmClient` + collect deltas, like `BuiltinSummarizer`), system prompt: "Generate a session title of at most 6 words in the user's language. Return only the title text, no quotes, no punctuation around it."; user turn: the message text truncated to 2000 chars.
  - Caller contract: on any error or empty result → fall back to `session_title(raw, TITLE_MAX_CHARS)`; write the outcome into the session head (title update via `store`), never fail or delay the turn — spawn the task detached (`tokio::spawn`) after the first user message is appended.
- [ ] **Step 1:** failing tests: (a) prompt contains budget/6-words rule; (b) fallback helper `or_fallback(Err(..), raw)` returns truncated `session_title`; (c) fallback on empty model output.
- [ ] **Step 2:** FAIL.
- [ ] **Step 3:** implement `title.rs` + wire: in the prompt handler, when `roles.title.is_some()` and this is the session's first user message, spawn `generate_title` and update the head; when role unset, keep current behavior (head already stores truncation — verify and leave).
- [ ] **Step 4:** PASS, clippy.
- [ ] **Step 5:** `git commit -m "feat(title): session title generation from a configured small model"`

### Task 5: ACP providers/list + providers/set (runtime switching)

**Files:**
- Modify: `crates/buran/src/acp/server.rs`
- Test: `crates/buran/tests/acp_providers.rs` (new integration test; model responses via `hclient-mock` per repo testing rules)

**Interfaces:**
- Consumes: `Config.providers`, `Config.roles.session`.
- Produces:
  - `providers/list` handler → `ListProvidersResponse::new(vec![ProviderInfo::new(...)])`: one entry per configured provider, `provider_id` = registry name, `supported = vec![LlmProtocol::OpenAiCompat]` (use whatever variant the SDK exposes for OpenAI-compatible; confirm at implementation time), `required = (name == session provider's name)`, `current = Some(ProviderCurrentConfig { base_url, ... })` per SDK shape.
  - `providers/set` handler: `provider_id` must exist in the registry → swap the session's `LlmClient` (build with `LlmClient::new(&provider_config)`), update the transcript head's `provider`/`model` fields; unknown id → JSON-RPC error "unknown provider: <id>". Session model picks the provider's configured session role model.
- [ ] **Step 1:** failing integration test: spawn `buran serve` child (pattern from `crates/buran/tests/` existing ACP test), initialize, `providers/list` → assert registry names; `providers/set` with valid id → subsequent prompt streams (MockTransport frames) succeed; `providers/set` with unknown id → JSON-RPC error response.
- [ ] **Step 2:** FAIL (handlers unregistered).
- [ ] **Step 3:** implement handlers following the existing `SetSessionModeRequest` registration pattern in `server.rs`; swap client under the same lock/mutex discipline the mode handler uses. Mark code comment: "ACP providers/* is an UNSTABLE extension in agent-client-protocol 5.3 (not in the spec); buran implements it for registry clients."
- [ ] **Step 4:** test PASS, full `cargo test` green.
- [ ] **Step 5:** `git commit -m "feat(acp): providers/list + providers/set for runtime model switching"`

### Task 6: command_guard config surface + doctor/README/docs

**Files:**
- Modify: `crates/buran/src/doctor.rs` (report resolved roles), `README.md` (registry docs + "Migrating to the registry" section), `docs/adr/0015-provider-model-registry.md` (status: accepted)
- Test: `crates/buran/tests/config.rs` (guard role resolves; unset guard = None)

**Interfaces:**
- Consumes: `Config.roles.command_guard: Option<ResolvedModel>` (config only — the guard's verdict taxonomy and permission integration is a follow-up ADR per the spec's out-of-scope note; this task must NOT add guard execution code).
- Produces: doctor prints each configured role and its resolved `provider/model`; README documents the three tables and the manual migration from `[provider]`/inline `[compaction.summarizer]`/`[subagents.provider]`.
- [ ] **Step 1:** failing test: config with `[roles] command_guard = "p/m"` → `config.roles.command_guard.is_some()` with correct fields; absent → `None`.
- [ ] **Step 2:** FAIL only if loader dropped the field (Task 2 already carries it — then just assert and move on).
- [ ] **Step 3:** doctor output line per role; README sections; flip ADR status to `accepted`.
- [ ] **Step 4:** `cargo test`, `cargo fmt --check`, `cargo clippy -- -D warnings`.
- [ ] **Step 5:** `git commit -m "docs: registry README, migration guide, ADR 0015 accepted"`

## Out of scope (separate plan when scheduled)

- TUI model switcher UI (needs `providers/set` client-side support in `buran-tui`).
- command_guard verdict taxonomy + permission integration (follow-up ADR).
- Provider `module` transport field.
