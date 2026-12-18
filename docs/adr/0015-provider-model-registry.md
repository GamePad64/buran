# ADR 0015: Provider/model registry with role-based selection

- Status: accepted
- Date: 2026-12-13
- Deciders: buran owner (Alexander), via design discussion

## Context

Today buran configures exactly one LLM endpoint: a single `[provider]` table
(`base_url`, `api_key`/`api_key_env`, `model`, `context_window`). Every LLM
role in the harness — the session model, compaction summaries
(`[compaction.summarizer]`, ADR 0006), child agents
(`[subagents.provider]`, ADR 0011) — either reuses that endpoint or carries
its own inline mini-provider struct (`SummarizerProvider`). This has three
problems:

1. **No multi-provider switching.** Mainline harnesses (Claude Code, Zed)
   expose a model registry and switch models mid-session. The ACP contract
   already reserves `setSessionModel` for exactly this; buran cannot honor
   it because there is nothing to switch between.
2. **Utility roles duplicate credentials.** A cheap title-generator or
   summarizer at the same endpoint as the session model still re-declares
   `base_url` + key inline.
3. **Provider and model concerns are conflated.** `context_window` sits on
   the provider even though it is a property of the *model*.

### Design discussion (2026-12-13)

Settled shape: provider = connection point, model = per-model parameters,
roles = string references. Two later points from the discussion are part of
the decision:

- The `role`-namespace ambiguity (`[models."<p>/<m>"]` cards vs `[models.<role>]`
  selectors sharing one TOML namespace) is resolved by moving roles to a
  separate `[roles]` table.
- **Migration is manual** — no deprecated-alias layer. The old `[provider]`,
  `[compaction.summarizer]` (inline form), and `[subagents.provider]` stop
  parsing with a clear error; README documents the one-time port. No
  compatibility code forever.

## Decision

### Config shape

```toml
# Connection points. In the future a transport/connector module id lives here.
[providers.litellm]
base_url = "http://localhost:4000/v1"
api_key_env = "LITELLM_KEY"
# module = "..."        # future: transport module identifier

[providers.openrouter]
base_url = "https://openrouter.ai/api/v1"
api_key = "sk-..."

# Model cards. Key is "<provider>/<model>". Optional — a role may reference
# a "<provider>/<model>" with no card; the card only adds parameters.
[models."litellm/qwen3:0.6b"]
context = "128k"

[models."openrouter/anthropic/claude-opus-5.5"]
context = "200k"
temperature = 0.2
max_tokens = 8192

# Role selection. `session` is required for `buran serve` to have an LLM;
# the utility roles are optional (unset role = feature off).
[roles]
session       = "openrouter/anthropic/claude-opus-5.5"
title         = "litellm/qwen3:0.6b"
summarizer    = "litellm/qwen3:0.6b"
command_guard = "litellm/qwen3guard"
```

### Semantics

- **`[providers.<name>]`**: `base_url` (required), `api_key` or
  `api_key_env` (required, same precedence rules as today incl.
  `BURAN_API_KEY` override), optional future `module`. Nothing model-shaped
  lives here.
- **`[models."<provider>/<model>"]`**: the card. Known keys: `context`
  (string, `"128k"`/`"1m"`-style, parsed to a token count; replaces the
  provider-level `context_window`), plus a **fixed set** of request
  parameters (`temperature`, `max_tokens`, `top_p`) — not a free-form map,
  to keep the schema explicit. Unknown keys are a parse error.
- **`[roles]`**: fixed reserved keys only. `session` = the model the LLM
  loop uses; `title` = session-title generation (small model, one short
  call after the first user message; on failure falls back to the existing
  `session_title` truncation rule, never fails the turn); `summarizer` =
  compaction summaries (cascade: explicit role → session model; this
  finally wires ADR 0006's "cheaper model" use case);
  `command_guard` = shell-command classification that *strengthens*
  permission decisions (a `safe` verdict may auto-allow under `ask`
  policy); if the guard model is unset or unreachable, the existing
  permission flow applies unchanged — the guard never *weakens* a decision,
  only accelerates an allow. Values must reference an existing provider
  (`provider` part); the model part may omit a card. Unknown provider in a
  role value = loud startup error (same policy as an unknown TUI theme).

### Runtime model switching

- `initialize`/`newSession` expose the registry as the available-model list
  (per ACP `setSessionModel` semantics), so clients can switch the session
  model at runtime. Switching changes which registry entry the LLM loop
  streams from; transcript history is untouched (OpenAI-compatible
  endpoints, history is portable across models).
- The TUI gets a model switcher that sends `setSessionModel` over the
  existing ACP stdio channel — no new IPC surface.

### Implementation seams

- `Config.provider` is replaced by `providers: BTreeMap<String, ProviderConfig>`
  + resolved `roles: RolesConfig` where each role resolves to a
  `ResolvedModel { provider, model, card }` at load time; consumers never
  re-resolve.
- `SummarizerProvider` and the inline `subagents.provider` struct die;
  `[subagents]` gains `model = "<provider>/<model>"` (`None` = children
  inherit the session role, as today).
- Merge (ADR 0003, global → project): `[providers]` and `[models]` merge
  per-key (project wins), `[roles]` merges per-field — the same mechanics
  already used for provider fields and mcp_servers.

### Out of scope (recorded, not decided)

- The `module` field on providers: reserved name only; transport modules
  get their own ADR when designed.
- Command-guard prompt/policy details (verdict taxonomy, per-tool
  scoping): drafted in a follow-up ADR when the guard role is implemented;
  this ADR fixes only the config surface and the strengthen-not-weaken
  invariant.

## Consequences

- Breaking config change: `[provider]`, inline `[compaction.summarizer]`,
  inline `[subagents.provider]` fail to parse with a targeted error
  message pointing at README §"Migrating to the registry" (manual
  migration — a deliberate choice: no compatibility shims).
- One subsystem covers model switching, utility models, and the subagent
  provider — no per-role provider plumbing ever again.
- `setSessionModel` becomes an implemented ACP method instead of a
  reserved name.
- Tests: registry merge/validation unit tests; `setSessionModel` round-trip
  in the ACP integration test; title/guard fallback behavior tested with
  `hclient-mock`.
