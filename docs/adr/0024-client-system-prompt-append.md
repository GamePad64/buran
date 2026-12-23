# ADR 0024: Client system prompts are merged in `append` mode only

- Status: accepted
- Date: 2026-12-24
- Context: ACP `sessionCapabilities.systemPrompt` / `systemPrompt` on
  `newSession` / `loadSession` (agent-client-protocol v1).

## Context

ACP lets a client attach system-level instructions to a session
(`systemPrompt` on `newSession` / `loadSession`), gated by the agent
advertising `sessionCapabilities.systemPrompt`. buran did neither: the
field was ignored, and since the capability was not advertised, spec-
compliant clients never sent it. Clients (TUI, webui, mobile, Zed) still
need a way to add context — editor rules, "you are running on mobile,
answer briefly" — without touching project files.

## Decision

1. **Advertise `sessionCapabilities.systemPrompt` with no extra modes** —
   `append` only. `override` stays unadvertised.
2. **Merge, not replace.** The client text is appended to buran's own
   prompt (cwd, injection-hygiene contract, AGENTS.md, skills) inside a
   delimited block:

   ```
   <client-instructions>
   ...client text...
   </client-instructions>
   ```

   buran's prompt comes first: project instructions and the framing
   contract are the harness's identity, and the client block is an
   operator addition, not a replacement.
3. **Reject unsupported modes with an error and create/load no session.**
   `override` (or any future mode) is `INVALID_PARAMS` — the spec
   forbids treating an unadvertised mode as `append`.
4. **Idempotent re-apply.** On `loadSession` a client may re-send the
   same block; an identical `<client-instructions>` block is not
   duplicated. Different text appends as a second block (no silent
   replacement of what the original session ran with).
5. **Text blocks only.** Non-text content blocks are an error rather
   than silently dropped, per the spec's "MUST return an error for
   content blocks they do not support".
6. **No dedup policy across buran's own clients.** buran's TUI/webui do
   not send `systemPrompt` today, so in practice no doubling occurs;
   if one starts sending prompts, the idempotence check covers the
   loadSession re-send case.

## Consequences

- The merged prompt is stored in the `SessionHandle`, so a loaded
  session reproduces exactly what the creating client saw.
- Prompt-cache friendliness is preserved: the block is deterministic
  per (session, client) and appended last.
- Injection surface grows slightly (client text is system-level), but
  the client is the operator's own software — the same trust level as
  the ACP connection itself.

## Open questions

- Whether hub dialect (webui/mobile over hub) should surface a
  `systemPrompt` equivalent of its own, and whether it should reuse the
  same `<client-instructions>` block. Deferred until a client actually
  needs it.
