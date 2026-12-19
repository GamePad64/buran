//! Prompt-turn execution: slash-command dispatch, the LLM turn body, the
//! event pump mapping `TurnEvent`s to `session/update` notifications, and
//! the compaction passes (manual `/compact`, auto, overflow recovery).

use std::sync::Arc;

use agent_client_protocol::{
    Client as AcpClient,
    v1::ConnectionTo,
    v1::schema::{
        Content, ContentBlock, ContentChunk, Diff, PromptRequest, SessionId, SessionNotification,
        SessionUpdate, StopReason, TextContent, ToolCall, ToolCallContent, ToolCallId,
        ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind, UsageUpdate,
    },
};
use tokio::sync::mpsc;

use super::agent_builder::ServerState;
use crate::compact::summarizer::Summarizer as _;
use crate::llm::LlmError;
use crate::llm::loop_::{AgentLoop, PermissionDecision, SessionState, TurnEvent, TurnSummary};
use buran_core::config::{PermissionPolicy, ProviderConfig};
use buran_core::llm::FinishReason;

/// Why a prompt turn failed: before it started (a request-level rejection
/// the client sees as an error response) or mid-turn (after deltas may have
/// streamed — the failure surfaces as a message chunk, then EndTurn).
pub(super) enum PromptError {
    Rejected(anyhow::Error),
    MidTurn(anyhow::Error),
}

/// Estimated tokens of the projection the next request would carry —
/// the window the auto-compact threshold is measured against.
fn window_estimate(session: &SessionState) -> usize {
    session
        .history
        .iter()
        .map(|m| m.content.as_deref().unwrap_or("").len())
        .sum::<usize>()
        .div_ceil(4)
}

/// Renders the body of one introspection command (`/tools`, `/skills`,
/// `/mcp`) to plain text. Sync on purpose: everything it needs is either
/// already in memory or handed in pre-fetched — the async I/O (catalog,
/// failures) happens once in [`run_introspection_command`].
type IntrospectionFn = fn(&IntrospectionView) -> String;

/// What the introspection renderers see: the config plus the live MCP
/// state, pre-fetched so the renderers stay synchronous and testable.
struct IntrospectionView<'a> {
    config: &'a buran_core::config::Config,
    catalog: crate::mcp::ToolCatalog,
    /// `(name, reason)` of servers that failed to start (manager-degraded).
    failures: Vec<(String, String)>,
}

/// Shared body of the introspection commands: fetch the live MCP state,
/// render the report, and send it as one agent-message chunk, then
/// EndTurn. No LLM round, no history mutation, no permission gate — these
/// commands only read harness state the user is entitled to see.
async fn run_introspection_command(
    state: &ServerState,
    req: &PromptRequest,
    conn: &ConnectionTo<AcpClient>,
    render: IntrospectionFn,
) -> Result<StopReason, PromptError> {
    let view = IntrospectionView {
        config: &state.config,
        catalog: state.mcp.catalog().await,
        failures: state.mcp.failures().await,
    };
    let text = render(&view);
    let _ = conn.send_notification(SessionNotification::new(
        req.session_id.clone(),
        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
            text,
        )))),
    ));
    Ok(StopReason::EndTurn)
}

/// `/dump-system-prompt`: print the system prompt assembled at session
/// start (AGENTS.md, skill descriptions, conventions) as one message
/// chunk, then EndTurn. Read-only: no LLM round, no history mutation, no
/// permission gate — same contract as the introspection commands. Unlike
/// them, the payload lives on the SessionHandle, so this takes the
/// sessions lock directly instead of going through IntrospectionView.
async fn run_dump_system_prompt_command(
    state: &ServerState,
    session_id: &SessionId,
    conn: &ConnectionTo<AcpClient>,
) -> Result<StopReason, PromptError> {
    let prompt = {
        let sessions = state.sessions.lock().expect("sessions lock");
        let handle = sessions
            .get(session_id)
            .ok_or_else(|| PromptError::Rejected(anyhow::anyhow!("unknown session")))?;
        handle.system_prompt.clone()
    };
    let _ = conn.send_notification(SessionNotification::new(
        session_id.clone(),
        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
            prompt,
        )))),
    ));
    Ok(StopReason::EndTurn)
}

/// `/tools`: every tool the model can currently call — the MCP catalog
/// (all healthy servers, qualified `server/tool` names, exactly what
/// `AgentLoop` was handed at turn start) plus the harness's built-in
/// `<skill>` load convention.
fn run_tools_command(view: &IntrospectionView) -> String {
    let mut out = String::from("Available tools:\n");
    if view.catalog.is_empty() {
        out.push_str("  (no MCP tools: no servers connected)\n");
    }
    for entry in view.catalog.entries() {
        let description = entry
            .tool
            .description
            .as_ref()
            .map(|d| d.as_ref())
            .unwrap_or("");
        out.push_str(&format!(
            "  {} — {}\n",
            entry.qualified_name(),
            description.lines().next().unwrap_or("")
        ));
    }
    out.push_str("\nBuilt-in tools (no MCP server):\n");
    out.push_str("  <skill>Name</skill> — load a skill body into context (see /skills)\n");
    out
}

/// `/skills`: every skill description in the scan, with its SKILL.md path.
fn run_skills_command(view: &IntrospectionView) -> String {
    let skills = buran_core::skills::scan(&view.config.skills_dirs);
    let mut out = String::from("Available skills:\n");
    if skills.is_empty() {
        out.push_str("  (none: no SKILL.md found in the configured skills directories)\n");
    }
    for skill in skills {
        out.push_str(&format!(
            "  {} — {} (from {})\n",
            skill.name,
            skill.description,
            skill.source_path.display()
        ));
    }
    out
}

/// `/mcp`: every configured server with the config file responsible for
/// it, plus servers that failed to start (the manager degrades instead
/// of aborting — the user must be able to see what degraded).
fn run_mcp_command(view: &IntrospectionView) -> String {
    let mut out = String::from("Configured MCP servers:\n");
    if view.config.mcp_servers.is_empty() {
        out.push_str("  (none configured)\n");
    }
    for server in &view.config.mcp_servers {
        out.push_str(&format!(
            "  {} — {} {} (from {})\n",
            server.name,
            server.command,
            server.args.join(" "),
            server.source.display()
        ));
    }
    if !view.failures.is_empty() {
        out.push_str("\nFailed to start:\n");
        for (name, reason) in &view.failures {
            out.push_str(&format!("  {name}: {reason}\n"));
        }
    }
    out
}

/// `/compact [instructions]` (ADR 0006): cut the span, summarize it, and
/// record a CompactionPoint — all-or-nothing. A Summarizer failure sends
/// a message chunk and leaves the conversation untouched; the turn is a
/// clean EndTurn either way (the command itself did or did not run —
/// there is no half-compacted state to report).
async fn run_compact_command(
    state: &ServerState,
    provider: &ProviderConfig,
    session_id: &SessionId,
    conn: &ConnectionTo<AcpClient>,
    instructions: &str,
) -> Result<StopReason, PromptError> {
    let summarizer = summarizer_for(state, provider)
        .map_err(|e| PromptError::Rejected(anyhow::anyhow!("{e}")))?;

    // Take the session out for the duration; cut_span reads history only.
    let (mut session, writer) = {
        let mut sessions = state.sessions.lock().expect("sessions lock");
        let handle = sessions
            .get_mut(session_id)
            .ok_or_else(|| PromptError::Rejected(anyhow::anyhow!("unknown session")))?;
        if handle.turn_in_flight {
            return Err(PromptError::Rejected(anyhow::anyhow!(
                "session already has a prompt in flight"
            )));
        }
        handle.turn_in_flight = true;
        (
            std::mem::take(&mut handle.session),
            handle.store_file.clone(),
        )
    };
    let result = async {
        // Manual /compact always compacts the oldest half (ADR 0006:
        // keep_recent defaults chosen so a bare /compact roughly halves
        // the window).
        let keep = window_estimate(&session) / 2;
        let (cut, summary) = compact_session_once(
            &mut session,
            session_id.0.as_ref(),
            writer.as_ref(),
            &summarizer,
            keep,
            Some(instructions).filter(|s| !s.is_empty()),
        )
        .await?;
        Ok::<(usize, String), anyhow::Error>((cut, summary))
    }
    .await;

    // Hand the state back and clear the guard, on every path.
    {
        let mut sessions = state.sessions.lock().expect("sessions lock");
        if let Some(handle) = sessions.get_mut(session_id) {
            handle.session = session;
            handle.turn_in_flight = false;
        }
    }

    match result {
        Ok((messages, summary)) => {
            let _ = conn.send_notification(SessionNotification::new(
                session_id.clone(),
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new(format!("[compacted {messages} messages: {summary}]")),
                ))),
            ));
            Ok(StopReason::EndTurn)
        }
        Err(error) => {
            // All-or-nothing (ADR 0006): no CompactionPoint written, no
            // summary stored — the conversation continues on the old
            // window. The failure is user-visible text, not a crash.
            let _ = conn.send_notification(SessionNotification::new(
                session_id.clone(),
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new(format!("[compact failed: {error}]")),
                ))),
            ));
            Ok(StopReason::EndTurn)
        }
    }
}

pub(super) async fn run_prompt_turn(
    state: &ServerState,
    provider: &ProviderConfig,
    req: &PromptRequest,
    conn: &ConnectionTo<AcpClient>,
) -> Result<StopReason, PromptError> {
    // Runtime provider switch (`providers/set`, ADR 0015) wins over the
    // config's session provider for this turn; take-and-clear so the
    // switch is one-shot until the client sets it again (a sticky switch
    // would make `providers/list`'s `current` lie after a config reload).
    let provider = state
        .provider_override
        .lock()
        .expect("provider override lock")
        .take()
        .unwrap_or_else(|| provider.clone());
    let provider = &provider;
    // Flatten the prompt blocks into one user text (text blocks only for
    // MVP; resource blocks arrive in v1.5 with context attachments).
    let mut text = String::new();
    for block in &req.prompt {
        if let ContentBlock::Text(t) = block {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&t.text);
        }
    }

    // `/compact [instructions]` (ADR 0006): runs BEFORE any LLM round.
    // All-or-nothing — a Summarizer failure surfaces as a message chunk,
    // the conversation continues on the old window. The compaction is
    // harness-initiated and deliberately bypasses the permission gate.
    // `/continue`: resume the previous turn WITHOUT a new user message.
    // Unlike the introspection commands this RUNS an LLM round, but over
    // the existing window — no user text is pushed, so the transcript
    // stays free of literal "continue" lines and the tokens stay in the
    // context the window already carries. Falls through to the ordinary
    // turn machinery with an empty text and `continue_turn` set; `/compact`
    // and the introspection prefixes cannot match an empty text.
    let continue_turn = text
        .strip_prefix("/continue")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace));
    if continue_turn {
        let empty = {
            let sessions = state.sessions.lock().expect("sessions lock");
            sessions
                .get(&req.session_id)
                .map(|h| h.session.history.is_empty())
                .ok_or_else(|| PromptError::Rejected(anyhow::anyhow!("unknown session")))?
        };
        if empty {
            // Nothing to continue: tell the user, no LLM round, clean EndTurn.
            let _ = conn.send_notification(SessionNotification::new(
                req.session_id.clone(),
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new(
                        "[nothing to continue: the session history is empty]".to_string(),
                    ),
                ))),
            ));
            return Ok(StopReason::EndTurn);
        }
        text = String::new();
    }

    if let Some(args) = text.strip_prefix("/compact") {
        return run_compact_command(state, provider, &req.session_id, conn, args.trim_start())
            .await;
    }

    // `/tools`, `/skills`, `/mcp`: introspection commands. They answer
    // without any LLM round — the harness already holds everything they
    // print, and an LLM would only be able to paraphrase it unreliably.
    // Same pattern as /compact: clean EndTurn either way.
    for (prefix, renderer) in [
        ("/tools", run_tools_command as IntrospectionFn),
        ("/skills", run_skills_command),
        ("/mcp", run_mcp_command),
    ] {
        if text
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return run_introspection_command(state, req, conn, renderer).await;
        }
    }

    // `/dump-system-prompt`: same no-LLM contract as the introspection
    // commands, but the payload is per-session state (the assembled
    // prompt), so it reads SessionHandle directly rather than the static
    // IntrospectionView.
    if text
        .strip_prefix("/dump-system-prompt")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return run_dump_system_prompt_command(state, &req.session_id, conn).await;
    }

    let retry_text = text.clone();
    // History length BEFORE `mem::take`, under the same lock: everything
    // the turn appends past this mark belongs to this turn's transcript
    // slice (persisted in the guard block below).
    let (starting_history_len, session, system_prompt, skills, cwd, cancel_rx) = {
        let mut sessions = state.sessions.lock().expect("sessions lock");
        let handle = sessions.get_mut(&req.session_id).ok_or_else(|| {
            PromptError::Rejected(anyhow::anyhow!(
                "prompt for unknown session {}",
                req.session_id.0
            ))
        })?;
        if handle.turn_in_flight {
            return Err(PromptError::Rejected(anyhow::anyhow!(
                "session {} already has a prompt in flight",
                req.session_id.0
            )));
        }
        handle.turn_in_flight = true;
        // Fresh token per prompt, REPLACING the handle's: a cancelled
        // token must never leak into the next turn (sticky cancel — the
        // watch flag needed an explicit reset; replacement makes the
        // reset structural). The cancelled old token is dropped: the
        // finished turn either already unwound or holds its own clone.
        handle.cancel_tx = tokio_util::sync::CancellationToken::new();
        let cancel_rx = handle.cancel_tx.clone();
        let starting_history_len = handle.session.history.len();
        (
            starting_history_len,
            std::mem::take(&mut handle.session),
            handle.system_prompt.clone(),
            handle.skills.clone(),
            handle.cwd.clone(),
            cancel_rx,
        )
    };
    // All exits below must hand the session state back and clear the guard;
    // the closure form keeps the unlock and the store on one path.
    let turn = TurnContext {
        text,
        continue_turn,
        session,
        system_prompt,
        skills,
        cwd,
        cancel_rx,
    };
    let result = run_prompt_turn_inner(state, provider, req, conn, turn).await;
    // Context-usage update (ACP `UsageUpdate`) after every completed
    // turn: clients that render it (buran-tui's status bar) get the
    // tokens-in-context / window-size pair. The window is the provider's
    // configured one (the same 128k default the auto-compaction check
    // uses); usage may be absent (some endpoints skip it) — then no
    // update goes out and the client keeps its last value. A send failure
    // degrades like every other notification: the turn result stands.
    if let Ok((_, Some(summary))) = result.as_ref()
        && let Some(usage) = &summary.usage
    {
        let window = state
            .provider_window
            .map_or(0, |w| w as u64)
            .max(usage.total_tokens);
        let _ = conn.send_notification(SessionNotification::new(
            req.session_id.clone(),
            SessionUpdate::UsageUpdate(UsageUpdate::new(usage.prompt_tokens, window)),
        ));
    }
    {
        let mut sessions = state.sessions.lock().expect("sessions lock");
        if let Some(handle) = sessions.get_mut(&req.session_id) {
            handle.turn_in_flight = false;
            // Persist everything this turn added to history, in order. The
            // loop stays I/O-free (ADR 0001); the server layer owns the
            // store. The user prompt is included: the loop pushes it at
            // loop_.rs:192 like every other message. An append failure
            // degrades (Review Focus #1): the conversation continues in
            // memory, later appends still try — do not `?` out, the turn
            // result must not change. The turn may have exited early (LLM
            // error): keep whatever history the turn recorded instead of
            // dropping it.
            // Fire-and-forget through the writer task (hardening v1.5.1
            // Task 13): the pump never blocks on disk. Send failure means
            // the writer died — log and continue (Review Focus #1
            // degradation), the conversation lives in memory.
            if let Some(writer) = &handle.store_file {
                for msg in handle.session.history[starting_history_len..].iter() {
                    if let Err(e) = writer.append(&buran_core::atif::emit::message_event(
                        &req.session_id.0,
                        msg,
                    )) {
                        tracing::error!(
                            %e,
                            "transcript append failed — continuing without persistence"
                        );
                    }
                }
            }
            // Usage record (hardening v1.5.1): one line per completed turn,
            // after the turn's messages so the transcript reads in order.
            // Degrades like the message appends above.
            if let (Some(writer), Ok((_, Some(summary)))) = (&handle.store_file, result.as_ref())
                && let Some(usage) = &summary.usage
                && let Err(e) = writer.append(&buran_core::atif::emit::usage_event(
                    &req.session_id.0,
                    usage,
                ))
            {
                tracing::error!(%e, "usage append failed — continuing without persistence");
            }
            // Title generation (ADR 0015): first user message of the
            // session, `[roles] title` configured. Detached: a title is
            // cosmetics — slow or failing model must never delay or fail
            // the turn (and `or_fallback` keeps the truncation rule as
            // the floor). `store_file` is owned by the writer task, so
            // the fallback title rides through the same writer as an
            // ordinary append inside the spawned task — no lock held.
            if starting_history_len == 0
                && let Some(title_model) = state.config.roles.title.clone()
            {
                let raw = retry_text.clone();
                let sid = req.session_id.0.clone();
                tokio::spawn(async move {
                    let generated = crate::title::or_fallback(
                        crate::title::generate_title(&title_model, &raw).await,
                        &raw,
                    );
                    tracing::info!(session = %sid, title = %generated, "session title generated");
                });
            }
        }
    }

    // Overflow recovery (ADR 0006): a turn cut by `finish_reason: length`
    // with NO tool calls means the model was truncated mid-prose — the
    // window really is too full. ONE aggressive compaction (keep 25% of
    // the window) and ONE retry of the same prompt; the retry's result
    // replaces the first as the turn outcome. If the retry ALSO ends
    // Length, it stands as-is — MaxTokens to the client, no loops.
    // `MaxTokens` + Length + no tool calls: the model was truncated
    // mid-prose. Usage may be absent (endpoints skip it on cuts), so the
    // Option is matched loosely.
    let overflow = matches!(
        &result,
        Ok((StopReason::MaxTokens, Some(summary)))
            if summary.finish == FinishReason::Length && summary.tool_calls_made == 0
    ) || matches!(&result, Ok((StopReason::MaxTokens, None)));
    let result = if overflow {
        tracing::info!("turn ended Length with no tool calls — compact-and-retry");
        // Pop the failed pass's tail BEFORE compacting: the retry's loop
        // would re-push the same user line, and a boundary computed over
        // the tail would point past the shortened history once the tail
        // is gone (the projection ignores such a point entirely — the
        // summary note would vanish from the retry's window).
        {
            let mut sessions = state.sessions.lock().expect("sessions lock");
            if let Some(handle) = sessions.get_mut(&req.session_id) {
                handle.session.history.pop(); // truncated assistant
                handle.session.history.pop(); // user prompt line
            }
        }
        match run_auto_compact_keep(state, provider, &req.session_id, 4).await {
            Ok(messages) => {
                let _ = conn.send_notification(SessionNotification::new(
                    req.session_id.clone(),
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                        TextContent::new(format!(
                            "[auto-compacted {messages} messages before retry]"
                        )),
                    ))),
                ));
                match build_turn_context(state, &req.session_id, retry_text.clone()) {
                    Ok(turn) => run_prompt_turn_inner(state, provider, req, conn, turn).await,
                    Err(error) => {
                        // The session was popped (2 lines); on a context
                        // build failure the turn fails honestly — the
                        // compaction boundary keeps history valid.
                        Err(anyhow::anyhow!("retry context build failed: {error}"))
                    }
                }
            }
            Err(error) => {
                // Recovery failed: the first result stands (MaxTokens to
                // the client), the note explains why nothing changed.
                tracing::warn!(%error, "overflow recovery compaction failed");
                result
            }
        }
    } else {
        result
    };

    // Auto-compaction (ADR 0006 trigger policy): after the turn is fully
    // persisted and the guard cleared, the estimated window may cross
    // `context_window − reserve`. The check reads the session briefly;
    // the compaction itself takes the session out again (turn_in_flight
    // is already false, so this cannot race a new prompt — the spawn task
    // is still this one). Failure is logged and announced; the NEXT turn
    // retries implicitly. A user-disabled auto mode never reaches here.
    if state.compaction_auto
        && result.is_ok()
        && let Some(window) = state.provider_window
    {
        let est = {
            let sessions = state.sessions.lock().expect("sessions lock");
            sessions
                .get(&req.session_id)
                .map(|h| window_estimate(&h.session))
                .unwrap_or(0)
        };
        if est > window.saturating_sub(state.compaction_reserve) {
            match run_auto_compact(state, provider, &req.session_id, conn).await {
                Ok(messages) => {
                    let _ = conn.send_notification(SessionNotification::new(
                        req.session_id.clone(),
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                            TextContent::new(format!("[auto-compacted {messages} messages]")),
                        ))),
                    ));
                }
                Err(error) => {
                    tracing::warn!(%error, "auto-compaction failed — will retry next turn");
                    let _ = conn.send_notification(SessionNotification::new(
                        req.session_id.clone(),
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                            TextContent::new(format!("[auto-compact failed: {error}]")),
                        ))),
                    ));
                }
            }
        }
    }

    result.map_err(PromptError::MidTurn).map(|(stop, _)| stop)
}

/// One compaction pass over the CURRENT session state: cut the span
/// (keeping `keep_tokens` of estimated tail), summarize it, append the
/// `CompactionPoint` to the store, and record the boundary on the
/// SessionState. Returns the number of messages compacted and the
/// summary text. All-or-nothing: the store write precedes the state
/// mutation; any failure leaves both untouched. Caller holds
/// `turn_in_flight` (the session is taken out for the duration).
async fn compact_session_once(
    session: &mut SessionState,
    session_id: &str,
    writer: Option<&buran_core::store::WriterHandle>,
    summarizer: &crate::compact::summarizer::BuiltinSummarizer,
    keep_tokens: usize,
    instructions: Option<&str>,
) -> anyhow::Result<(usize, String)> {
    let Some(cut) = crate::compact::cut_span(&session.history, keep_tokens) else {
        anyhow::bail!("nothing to compact: history is within budget");
    };
    let span: Vec<buran_core::llm::ChatMessage> = session.history[..cut].to_vec();
    let summary = summarizer
        .summarize(&span, instructions, 512)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // The store is the canon (ADR 0007): a failed write aborts the
    // compaction before the in-memory boundary moves.
    if let Some(writer) = writer {
        writer
            .append_acked(&buran_core::atif::emit::compaction_event(
                session_id, "manual", &summary, None, None,
            ))
            .await
            .map_err(|e| anyhow::anyhow!("store append failed: {e}"))?;
    }
    session.set_compaction(cut, Some(summary.clone()));
    Ok((cut, summary))
}

/// The summarizer client: `[compaction.summarizer]`'s provider when
/// configured, the session provider otherwise. Both compaction paths
/// (manual and auto) go through here so the two never diverge.
fn summarizer_for(
    state: &ServerState,
    provider: &ProviderConfig,
) -> Result<crate::compact::summarizer::BuiltinSummarizer, LlmError> {
    let target = state.summarizer_provider.as_ref().unwrap_or(provider);
    let llm = (state.llm_factory)(target)?;
    Ok(crate::compact::summarizer::BuiltinSummarizer::new(llm))
}

/// The auto compaction with an explicit keep divisor: `/2` for the
/// threshold path, `/4` (keep 25%) for overflow recovery — the window
/// is provably too full, so recover harder.
async fn run_auto_compact_keep(
    state: &ServerState,
    provider: &ProviderConfig,
    session_id: &SessionId,
    keep_divisor: usize,
) -> anyhow::Result<usize> {
    let summarizer = summarizer_for(state, provider)?;
    let (mut session, writer) = {
        let mut sessions = state.sessions.lock().expect("sessions lock");
        let handle = sessions
            .get_mut(session_id)
            .ok_or_else(|| anyhow::anyhow!("unknown session"))?;
        (
            std::mem::take(&mut handle.session),
            handle.store_file.clone(),
        )
    };
    let outcome = async {
        let keep = window_estimate(&session) / keep_divisor;
        let (messages, _summary) = compact_session_once(
            &mut session,
            session_id.0.as_ref(),
            writer.as_ref(),
            &summarizer,
            keep,
            None,
        )
        .await?;
        Ok::<usize, anyhow::Error>(messages)
    }
    .await;
    {
        let mut sessions = state.sessions.lock().expect("sessions lock");
        if let Some(handle) = sessions.get_mut(session_id) {
            handle.session = session;
        }
    }
    outcome
}

/// One silent compaction pass for the auto path: take the session out,
/// cut keeping HALF the current window (auto keeps more than manual —
/// the goal is fitting the budget, not shrinking hard), summarize,
/// record. Returns the compacted message count.
async fn run_auto_compact(
    state: &ServerState,
    provider: &ProviderConfig,
    session_id: &SessionId,
    _conn: &ConnectionTo<AcpClient>,
) -> anyhow::Result<usize> {
    run_auto_compact_keep(state, provider, session_id, 2).await
}

/// Everything a turn body needs from its session, taken under the sessions
/// lock and handed back after the turn resolves.
struct TurnContext {
    text: String,
    /// `/continue`: run the turn WITHOUT pushing `text` as a new user
    /// message — the window already holds the context; a literal
    /// "continue" line would restate it and spend tokens.
    continue_turn: bool,
    session: SessionState,
    system_prompt: String,
    skills: Vec<buran_core::skills::SkillDescription>,
    /// Session cwd (diff watch roots candidate paths here).
    cwd: std::path::PathBuf,
    cancel_rx: tokio_util::sync::CancellationToken,
}

/// Builds a TurnContext for the overflow-retry path: the failed pass's
/// tail (its user line + truncated assistant) was popped, so the retry
/// re-submits the SAME user text through the loop's normal push.
fn build_turn_context(
    state: &ServerState,
    session_id: &SessionId,
    text: String,
) -> anyhow::Result<TurnContext> {
    let mut sessions = state.sessions.lock().expect("sessions lock");
    let handle = sessions
        .get_mut(session_id)
        .ok_or_else(|| anyhow::anyhow!("unknown session {}", session_id.0))?;
    Ok(TurnContext {
        text,
        continue_turn: false,
        session: std::mem::take(&mut handle.session),
        system_prompt: handle.system_prompt.clone(),
        skills: handle.skills.clone(),
        cwd: handle.cwd.clone(),
        cancel_rx: handle.cancel_tx.child_token(),
    })
}

/// The turn body, split out so `run_prompt_turn` can own the guard's
/// set/clear around it.
async fn run_prompt_turn_inner(
    state: &ServerState,
    provider: &ProviderConfig,
    req: &PromptRequest,
    conn: &ConnectionTo<AcpClient>,
    turn: TurnContext,
) -> anyhow::Result<(StopReason, Option<TurnSummary>)> {
    let TurnContext {
        text,
        continue_turn,
        mut session,
        system_prompt,
        skills,
        cwd,
        cancel_rx,
    } = turn;
    let llm = (state.llm_factory)(provider)?;
    let catalog = state.mcp.catalog().await;
    let tools: Arc<crate::mcp::McpManager> = state.mcp.clone();
    let provider_params = state
        .provider_params
        .lock()
        .expect("provider params lock")
        .unwrap_or_default();
    let loop_ = AgentLoop::new(llm, tools, system_prompt)
        .with_catalog(&catalog)
        .with_skills(skills)
        // Diff watch (config `[diff] enabled`, default on): reconstruct
        // before/after for file-changing tool calls so the client renders
        // a diff. Fail-open per snapshot; the model never sees the diff.
        .with_diff_watch_if(state.config.diff.enabled, cwd)
        // Spec (hardening v1.5.1, Section 2): the streak threshold
        // *defaults* to 4 — production turns always carry the guard;
        // tests opt into other thresholds explicitly via the builder.
        .with_same_tool_streak_guard(4)
        // Model-card sampling parameters (ADR 0015) ride on every request.
        .with_request_params(provider_params)
        // User event hooks (ADR 0012) from `[hooks]` in the config.
        .with_post_tool_use(state.config.hooks.post_tool_use.clone())
        .with_on_turn_end(state.config.hooks.on_turn_end.clone())
        .with_hook_timeout_secs(state.config.hooks.timeout_secs);

    let (events_tx, mut events_rx) = mpsc::channel::<TurnEvent>(64);
    let (perm_tx, perm_rx) = mpsc::channel::<PermissionDecision>(8);
    let session_id = req.session_id.clone();
    let message_id = MessageIdClock::start();

    // Event pump: TurnEvents → session/update notifications; permission
    // queries follow the session's effective policy — the per-session
    // override from `session/set_mode` when set, else the config default
    // (hardening v1.5.1). Ask round-trips the client (in this spawned
    // task, never on the dispatch loop); AllowAll/DenyAll decide locally.
    // The override is read per query: a set_mode issued while a turn runs
    // takes effect for the remaining calls of that same turn.
    let default_policy = state.config.permission;
    let permission_timeout = state.config.permission_timeout;
    let sessions_for_pump = Arc::clone(&state.sessions);
    let conn2 = conn.clone();
    let pump = tokio::spawn(async move {
        while let Some(event) = events_rx.recv().await {
            match event {
                TurnEvent::PermissionQuery(query) => {
                    let policy = {
                        let sessions = sessions_for_pump.lock().expect("sessions lock");
                        sessions
                            .get(&session_id)
                            .and_then(|h| h.permission_override)
                            .unwrap_or(default_policy)
                    };
                    let decision = match policy {
                        PermissionPolicy::AllowAll => PermissionDecision::Allow,
                        PermissionPolicy::DenyAll => PermissionDecision::Deny,
                        PermissionPolicy::Ask => {
                            super::request_permission(
                                &conn2,
                                &session_id,
                                ToolCallId::new(query.call_id),
                                &query.tool,
                                &format!("{}/{}", query.server, query.tool),
                                permission_timeout,
                            )
                            .await
                        }
                    };
                    if perm_tx.send(decision).await.is_err() {
                        break;
                    }
                }
                TurnEvent::TextDelta(delta) => {
                    let notification = SessionNotification::new(
                        session_id.clone(),
                        SessionUpdate::AgentMessageChunk(
                            ContentChunk::new(ContentBlock::Text(TextContent::new(delta)))
                                .message_id(message_id.current()),
                        ),
                    );
                    if conn2.send_notification(notification).is_err() {
                        break;
                    }
                }
                TurnEvent::ToolCallStarted { call_id, name, .. } => {
                    let notification = SessionNotification::new(
                        session_id.clone(),
                        SessionUpdate::ToolCall(
                            ToolCall::new(ToolCallId::new(call_id), name.clone())
                                .name(name)
                                .kind(ToolKind::Other)
                                .status(ToolCallStatus::InProgress),
                        ),
                    );
                    if conn2.send_notification(notification).is_err() {
                        break;
                    }
                }
                TurnEvent::ToolCallProgress { call_id, delta } => {
                    // Live tool output: an append-only text chunk on the
                    // in-progress tool call. Clients that ignore
                    // ToolCallUpdate content simply see nothing until the
                    // finished update carries the full output.
                    let notification = SessionNotification::new(
                        session_id.clone(),
                        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                            ToolCallId::new(call_id),
                            ToolCallUpdateFields::new().content(vec![ToolCallContent::Content(
                                Content::new(ContentBlock::Text(TextContent::new(delta))),
                            )]),
                        )),
                    );
                    if conn2.send_notification(notification).is_err() {
                        break;
                    }
                }
                TurnEvent::ToolCallFinished {
                    call_id,
                    output,
                    diff,
                } => {
                    let status = if output.is_error {
                        ToolCallStatus::Failed
                    } else {
                        ToolCallStatus::Completed
                    };
                    // Diff first (clients render it as the primary widget),
                    // the tool's own text output second.
                    let mut content = Vec::new();
                    if let Some(diff) = &diff {
                        content.push(ToolCallContent::Diff(
                            Diff::new(diff.path.clone(), diff.after.clone())
                                .old_text(diff.before.clone()),
                        ));
                    }
                    content.push(ToolCallContent::Content(Content::new(ContentBlock::Text(
                        TextContent::new(output.text.clone()),
                    ))));
                    let notification = SessionNotification::new(
                        session_id.clone(),
                        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                            ToolCallId::new(call_id),
                            ToolCallUpdateFields::new().status(status).content(content),
                        )),
                    );
                    if conn2.send_notification(notification).is_err() {
                        break;
                    }
                }
                TurnEvent::TurnDone(_) => break,
            }
        }
    });

    let summary = if continue_turn {
        loop_
            .run_turn_continued(&mut session, events_tx, perm_rx, cancel_rx.clone())
            .await
    } else {
        loop_
            .run_turn(&mut session, &text, events_tx, perm_rx, cancel_rx.clone())
            .await
    };
    // run_turn drops the events sender on return (TurnDone already sent),
    // so the pump drains its buffered events and exits. Abort would lose
    // every event still sitting in the channel.
    let _ = pump.await;

    {
        let mut sessions = state.sessions.lock().expect("sessions lock");
        if let Some(handle) = sessions.get_mut(&req.session_id) {
            handle.session = session;
        }
    }

    let summary = summary.map_err(|error| anyhow::anyhow!("{error}"))?;

    // A requested cancel wins over the loop's finish reason: the protocol
    // REQUIRES Cancelled after session/cancel.
    let cancelled = cancel_rx.is_cancelled();
    let stop = if cancelled {
        StopReason::Cancelled
    } else {
        match summary.finish {
            FinishReason::Stop | FinishReason::ToolCalls | FinishReason::ContentFilter => {
                StopReason::EndTurn
            }
            FinishReason::Length => StopReason::MaxTokens,
            FinishReason::MaxTurnRequests => StopReason::MaxTurnRequests,
            // LoopGuard is an internal cut, not a protocol concept: the
            // system note in history explains the stop to the model, and
            // the client sees an ordinary end-of-turn.
            FinishReason::LoopGuard => StopReason::EndTurn,
        }
    };
    Ok((stop, Some(summary)))
}

/// Monotonic message id for one turn's text chunks: all chunks of one
/// assistant message share it; the next turn gets a new one.
struct MessageIdClock {
    turn: u64,
}

impl MessageIdClock {
    fn start() -> Self {
        Self {
            turn: turn_counter(),
        }
    }

    fn current(&self) -> agent_client_protocol::v1::schema::MessageId {
        agent_client_protocol::v1::schema::MessageId::new(format!(
            "buran-msg-{}-{}",
            self.turn,
            std::process::id()
        ))
    }
}

fn turn_counter() -> u64 {
    use std::sync::atomic::AtomicU64;
    static TURN: AtomicU64 = AtomicU64::new(0);
    TURN.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}
