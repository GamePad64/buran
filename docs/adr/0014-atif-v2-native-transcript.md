# ADR 0014: ATIF v2.0 events as the native session transcript format

**Status**: Accepted
**Date**: 2026-11-29
**Supersedes**: the record schema of ADR 0007 (storage *model* unchanged — see below)
**References**:

- [harbor-framework/harbor PR #4134 — RFC 0004: Agent Trajectory Interchange Format v2.0](https://github.com/harbor-framework/harbor/pull/4134) (ATIF-v2.0: `"events"` / `"trajectories"` NDJSON documents)

## Context

Since v1.5, buran persists sessions as an append-only JSONL transcript of
internal `TranscriptRecord` values (`Message`, `CompactionPoint`, `Metadata`,
`Usage`). The format is private: nothing else can read a buran session, and
everything buran wants to record (compaction, forks, subagents, tool traffic,
token usage) needs its own ad-hoc record type.

ATIF v2.0 (draft, harbor RFC 0004) defines exactly the document we were
hand-rolling: an NDJSON `"events"` stream (`.atif-e.jsonl`) whose line 1 is a
`meta` header and whose body lines are `event` records mapping 1:1 onto
harness-native events, plus a deterministic Stream Consolidation Algorithm that
folds an events stream into a consolidated `"trajectories"` document for
interchange and analysis. The RFC explicitly lists ACP among the streaming
topologies it models (pattern 2: unkeyed sequential items). An ecosystem of
converters and consumers (Harbor, NeMo, Phoenix, Letta) already targets it.

The owner's decision: use ATIF v2.0 directly as buran's native format,
extending via the spec's namespaced `extensions` where buran needs something
the spec does not model.

## Decision

1. **The native session file is an ATIF v2.0 `"events"` document** named
   `<uuidv7>.atif-e.jsonl` in the same store root
   (`~/.local/state/buran/sessions/`). The UUIDv7 file name equals the
   document's `trajectory_id`; `session_id` mirrors it (ATIF makes
   `session_id` optional — we always set it, one trajectory per file).
2. **Line 1 is the ATIF `meta` header** (`schema_version: "ATIF-v2.0"`,
   `document_type: "events"`). Line 2 is an `event` carrying a
   `TrajectoryPatch` head: `agent` (name `buran`, version, `model`),
   `environments` (`cwd`, OS, VCS state), `status: "running"`, and lineage
   (`parent_trajectory_id` + `parent_reason: "fork"` or `"subagent"` when the
   session was forked or spawned). This replaces `TranscriptMeta` — the
   catalog reads `list` fields from these two lines.
3. **Turn traffic maps 1:1** per the RFC's streaming rules:
   - user text → `event.step` (`source: "user"`);
   - assistant prose → `event.step` (`source: "agent"`, `content` text parts);
   - assistant tool requests → the same agent `step`'s `actions[]` (one
     `Action` per call, `action_id = tool call id`, qualified `name`,
     `arguments` parsed from the wire JSON-string);
   - tool results → later `event.action` updates (`output`, `errored`,
     `end_time`), correlated by `action_id` — the R2 shape;
   - stop reason → `step.stop_reason`; token usage → `step.metrics`
     (OpenAI-compatible endpoints are already inclusive: `input_tokens` /
     `output_tokens` map directly, `cached_tokens` → `cache_read_tokens`).
4. **Compaction** is a `source: "system"` step carrying `Step.compaction`
   (`CompactionInfo`: `trigger`, `boundary: "replace"`, `summary`,
   `tokens_before`/`tokens_after`). The SessionState window projection is
   unchanged — `window()` consumes the same boundary/summary pair the old
   `CompactionPoint` carried.
5. **Permissions**: an approved/denied permission request is a later
   `event.action` update carrying `ApprovalInfo` (`decision`, `authority:
   "user"`). Asynchronous client answers land as their own event once the
   answer arrives, per the RFC's R2 enrichment rule.
6. **buran-specific data lives in `extensions["dev.buran.v1"]`** on the
   relevant record (e.g. internal status codes, hook outcomes). Nothing
   buran-private is ever a top-level field.
7. **`buran sessions export <id>`** consolidates the events document into a
   `.atif.jsonl` `"trajectories"` document (single-trajectory subset of the
   RFC's Phase 1–3: no branch machinery, since our writer emits linear
   streams; subagent/fork lineage appears as sibling-trajectory pointers only
   when the referenced files are in scope). Interchange is a read-side
   concern; the live store never rewrites.
8. **Old transcripts** (pre-0014 `TranscriptRecord` files, `*.jsonl`) are
   detected by line 1 not carrying an ATIF `meta` header. `open`/`list`
   still read them through a legacy shim that upgrades records in memory;
   new writes only ever produce ATIF. `--fork` of a legacy session writes
   ATIF. No on-disk rewrite ever happens to an existing file.

ADR 0007's storage model is untouched: one append-only file per session, the
directory listing is the catalog, crash tolerance (torn final line, unknown
row types skipped) — the ATIF reader rules mandate exactly these semantics,
so ADR 0007's reader invariants carry over verbatim.

## Consequences

- Every buran session is immediately consumable by ATIF tooling (Harbor,
  Phoenix, converters) without a buran-specific adapter.
- The wire schema is externally governed; changes cost a bump to
  `schema_version` minor handling ("readers SHOULD accept any ATIF-v2.x
  minor").
- Things ATIF does not model cannot be top-level fields — they go through
  the `dev.buran.v1` extension namespace, trading a bit of indirection for
  compatibility.
- The legacy shim is permanent until a breaking release removes it; it is
  small (four record types → events).

## Open question

ATIF v2.0 is a Draft RFC. If the harbor PR is amended incompatibly, buran
pinned to `ATIF-v2.0` as written in PR #4134; a later alignment is a format
minor (schema version string) plus writer/reader tweaks, not an architecture
change.
