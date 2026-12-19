# ADR 0018: FreeHand as a reference point — how far "the harness decides least" can go

- Status: informational (comparative; no code change)
- Date: 2026-12-19
- References: https://microsoft.github.io/FreeHand/, https://github.com/microsoft/FreeHand
  (code studied 2026-12-19: Python, `src/freehand/runtime/` is a stdlib-only ReAct loop)
- Relates to: ADR 0006 (compaction), project philosophy ("minimalism in the style of Pi")

## Context

FreeHand (Microsoft Research + Xi'an Jiaotong / Zhejiang / Fudan,
December 2026) is a general-purpose agent harness built on "The Bitter
Lesson" applied to harnesses: preset constraints that carry weaker models
become a cage for frontier models. Its whole system is three components:

1. **A ~200-word prompt** describing runtime mechanics only — no workflows,
   behavioral rules, or reminders.
2. **A single bash interface** — the model chooses each command's timeout and
   writes its own task-specific scripts.
3. **Context self-management** — conversation history lives in a file the
   model edits directly, replacing any fixed-threshold compaction.

Strategy, tool suite, and memory policy are not fixed before a task; the
model decides all three during execution. The thesis: "the best harness is
the one that decides the least."

### What the code actually shows (2026-12-19 source review)

- **transcript.json is the canonical context** (`runtime/agent.py`). It
  holds the raw API items (`{"items": [...]}` in the provider's native
  format — OpenAI Responses or Anthropic messages, converted when switching
  providers). After every turn the harness rewrites the file; the system
  prompt interpolates the real path into the model's hands.
- **Edits are adopted, not merged.** `load_transcript_if_edited` diffs by
  SHA: if the model edited the file (via bash, even mid-turn), the harness
  replaces its in-memory item list with the file's contents and appends the
  turn's newer items (model output, tool results produced after the edit)
  as a tail. A file that fails to parse is rejected with a harness note; an
  edit the API rejects is reverted to `transcript.last_good.json`.
- **Guardrails around the model's freedom**, notably: `repair_tool_pairs`
  gives orphaned tool calls (crash mid-turn) synthetic error results so the
  next request stays valid; compaction — despite "no fixed-threshold
  compaction" in the marketing — exists as an **opt-in rolling summarizer
  (`runtime/compaction.py`, adapted from pi-mono)** with cut points,
  keep-recent budget, and an all-or-nothing apply that loses to a
  concurrent model edit; full pre-edit transcripts are archived to disk.
- **The "meter"** is a `[harness]` status line appended each turn: turn
  number, context tokens/window, in/out tokens, cost, elapsed time. The TUI
  plays a literal animated "slam" when the model shrinks its own context.
- **MCP exists but is not tools.** `freehand mcp` is a CLI (`tools`/`call`)
  over stdio or streamable HTTP; the model is told the server names and
  invokes servers through bash, on demand — no tool schemas in context
  until asked for. Server-side requests (sampling, roots, elicitation) are
  answered "not supported".
- **One tool, bash**: a single `bash` tool spec with a per-call `timeout_s`
  (default 120 s, capped at 86400 s); the model writes its own scripts.

Buran shares the minimalism instinct but fixes a protocol skeleton. This ADR
records where buran deliberately deviates and why, so the comparison is
available when the relevant surfaces are next revisited.

## Comparison

### Where buran and FreeHand agree

- **No built-in tools.** FreeHand's only tool is bash; buran's is the MCP
  surface. Both push capability out of harness code.
- **Providers are config, not code.** Neither hardcodes per-provider logic.
- **The harness is not the source of intelligence.** Behavioral guidance
  lives in text the user owns (AGENTS.md, skills), not in harness branches.

### Where buran deliberately keeps structure

1. **Protocols over a raw shell.** FreeHand collapses every interaction into
   bash. Buran keeps ACP (client ↔ agent) and MCP (agent ↔ tools) as typed
   boundaries. Rationale: FreeHand optimizes for a single frontier model
   reasoning about its own environment; buran optimizes for *interoperation*
   — a Zed client, arbitrary MCP servers, and a headless hub must compose
   without trusting the model to invent plumbing each run. The protocol
   skeleton is fixed precisely so the model-facing surface can stay minimal
   and the ecosystem around it stays legible.

2. **Compaction: invariant logic is harness-owned (ADR 0006).** FreeHand lets
   the model edit its own history file — but the code shows it is not
   unguarded: SHA-tracked adoption, `last_good` rollback, tool-pair repair,
   and an opt-in pi-style rolling summarizer (which loses to concurrent
   model edits) wrap the freedom. That is the same division buran draws,
   just with the mutation surface handed to the model instead of an MCP
   tool. Buran keeps the cut-point rules (never split a tool-call/result
   pair, append-only JSONL canon, all-or-nothing compactions) as
   correctness, not policy, and exposes only policy through config and the
   `Summarizer` seam. The FreeHand result is a useful data point for the
   `Summarizer` seam's future: if a model can genuinely manage its own
   context, the eventual `McpSummarizer` impl (the documented move path in
   ADR 0006) is the buran-shaped way to offer that — a `tools/call` that the
   model, or an MCP server, drives — rather than giving the model raw write
   access to the transcript canon. Notably FreeHand itself archives every
   pre-compaction transcript to disk — the same instinct as buran's
   append-only JSONL, reached from the opposite direction. The JSONL
   append-only invariant is what makes resume/fork (v1.5) trustworthy; a
   model-edited history file has no such ground truth.

3. **Permissions.** FreeHand has no permission surface to speak of — the
   model's bash is the machine. Buran keeps `session/request_permission`
   (ADR 0002) because buran runs *inside* the client's trust perimeter; the
   client, not the model, owns the filesystem and terminal. That ownership is
   the point of ACP and cannot be traded for model autonomy.

## Consequences

- **No code change.** FreeHand is recorded as a reference, not a roadmap.
- **For compaction specifically:** when the `McpSummarizer` move path is
  revisited, "model edits its own context" should be evaluated as an MCP
  tool (bounded, canonical-transcript-preserving) rather than as unguarded
  transcript mutation. The FreeHand experiment is the evidence to cite that
  strong models can carry this — and buran's JSONL canon is the guardrail
  that keeps it auditable.
- **Prompt philosophy:** FreeHand's ~200-word mechanics-only prompt supports
  keeping buran's harness-side prompt additions lean; AGENTS.md and skills
  remain the user-owned channels for anything behavioral.
- **Open question for the owner:** whether a future "FreeHand mode" (bash-only
  tool surface via a single MCP shell server, self-managed context via the
  summarizer seam) is worth a config preset. Deliberately not decided here;
  it would be pure config + one MCP server, so it can be added later without
  harness changes.
