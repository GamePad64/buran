//! The agent loop: one user prompt → streamed LLM turns → tool calls →
//! final answer (ADR 0001).
//!
//! Events flow out through an `mpsc` channel; permission decisions flow in
//! through another; a `watch` channel carries cancellation. Permission
//! *queries* ride the events channel (`TurnEvent::PermissionQuery`) because
//! the loop only holds the decision receiver — the server task watching the
//! events applies the policy (or asks the ACP client) and sends the decision
//! back.
//!
//! The loop owns no I/O beyond the LLM client and the `ToolCaller`.

use std::collections::BTreeMap;
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::{mpsc, watch};

use super::client::{ChatEvent, LlmClient};
use super::types::{
    ChatMessage, ChatRequest, FinishReason, FunctionCall, FunctionType, ToolCallReq, ToolDef,
    ToolDefFn, Usage,
};
use crate::mcp::{McpError, ToolOutput};

/// How tools reach the loop. `McpManager` implements it in production;
/// tests stub it. Object-safe via boxed futures (`Arc<dyn ToolCaller>`).
pub trait ToolCaller: Send + Sync {
    fn call<'a>(
        &'a self,
        qualified: &str,
        args: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, McpError>> + Send + 'a>>;

    /// Like [`Self::call`], but MCP progress messages (e.g. streamed shell
    /// output) arrive on `on_delta` as they land. The default forwards to
    /// [`Self::call`] — progressless callers lose nothing.
    fn call_streaming<'a>(
        &'a self,
        qualified: &str,
        args: serde_json::Value,
        mut on_delta: Box<dyn FnMut(String) + Send + 'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, McpError>> + Send + 'a>> {
        let _ = &mut on_delta;
        self.call(qualified, args)
    }
}

impl ToolCaller for crate::mcp::McpManager {
    fn call<'a>(
        &'a self,
        qualified: &str,
        args: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, McpError>> + Send + 'a>> {
        let qualified = qualified.to_string();
        Box::pin(async move {
            // Explicit path: the inherent method wins name resolution and
            // calling `self.call(..)` here would recurse into the trait.
            crate::mcp::McpManager::call(self, &qualified, args).await
        })
    }

    fn call_streaming<'a>(
        &'a self,
        qualified: &str,
        args: serde_json::Value,
        on_delta: Box<dyn FnMut(String) + Send + 'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, McpError>> + Send + 'a>> {
        let qualified = qualified.to_string();
        Box::pin(async move {
            // The callback fires inline in the manager's select loop; it is
            // sync, so it may only try_send (never await). Callers that need
            // async sends buffer instead.
            let on_delta = std::sync::Mutex::new(on_delta);
            crate::mcp::McpManager::call_with_progress(self, &qualified, args, move |message| {
                if let Ok(mut cb) = on_delta.lock() {
                    cb(message);
                }
                Box::pin(async {})
            })
            .await
        })
    }
}

/// A harness-native tool: registered directly on the loop, no MCP
/// server behind it (design 2026-12-13). Bare names — MCP wire names are
/// always `server__tool`, so the two namespaces cannot collide. Native
/// tools are read-only by contract: they skip the permission query and
/// the diff-watch snapshot.
pub trait NativeTool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema for the `parameters` field of the wire `ToolDef`.
    fn parameters(&self) -> serde_json::Value;
    fn call<'a>(
        &'a self,
        args: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, McpError>> + Send + 'a>>;
}

/// One turn's event stream, as consumed by the ACP server or a test.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnEvent {
    TextDelta(String),
    ToolCallStarted {
        call_id: String,
        name: String,
        args_pretty: String,
    },
    /// Incremental tool output (MCP progress message) for the call
    /// `call_id` — streamed to the client while the call runs.
    ToolCallProgress {
        call_id: String,
        delta: String,
    },
    /// The loop wants to run `server.tool` (`call_id` correlates with the
    /// started tool call); whoever watches the events stream must answer on
    /// the decision channel.
    PermissionQuery(PermissionQuery),
    ToolCallFinished {
        call_id: String,
        output: ToolOutput,
        /// Reconstructed file change, when the call modified a snapshotted
        /// file (diff-watch, see [`AgentLoop::with_diff_watch`]). `None`
        /// for read-only tools and when nothing changed.
        diff: Option<super::diff_watch::FileDiff>,
    },
    TurnDone(FinishReason),
}

/// A permission question from the loop: may `server` run `tool`?
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionQuery {
    pub server: String,
    pub tool: String,
    pub call_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow,
    Deny,
}

/// Conversation history for one session. The system prompt is kept
/// separately (rebuilt per request); `history` is what has been said.
#[derive(Debug, Default, Clone)]
pub struct SessionState {
    pub history: Vec<ChatMessage>,
    /// Message indices that start a compaction window (v1.5 storage hook).
    pub compaction_points: Vec<usize>,
    /// Stored summaries, one per compaction point (same order as
    /// `compaction_points`). `None` entries mean "point recorded, summary
    /// pending" — the projection ignores a pending point until its
    /// summary lands (all-or-nothing, ADR 0006).
    pub compaction_summaries: Vec<Option<String>>,
}

impl SessionState {
    /// Records a compaction boundary: everything before `at` projects as
    /// `summary`. Append-only, like the history itself.
    pub fn set_compaction(&mut self, at: usize, summary: Option<String>) {
        self.compaction_points.push(at);
        self.compaction_summaries.push(summary);
    }

    /// The messages the next LLM request carries: the newest SUMMARY (as
    /// a system note) + every message from its kept boundary onward.
    /// One definition — the loop, loadSession replay, and tests read the
    /// same window. Points without summaries (a failed compaction) and
    /// boundaries past the tail (torn-write edge) clamp safely to the
    /// full history.
    pub fn window(&self) -> Vec<ChatMessage> {
        // Newest point WITH a summary; pending points are invisible to
        // the projection (their compaction did not complete).
        let boundary = self
            .compaction_points
            .iter()
            .zip(&self.compaction_summaries)
            .filter_map(|(at, summary)| summary.as_ref().map(|s| (*at, s)))
            .max_by_key(|(at, _)| *at)
            .map(|(at, _)| at.min(self.history.len()))
            // A boundary AT the tail cannot stand in for a tail that does
            // not exist — and a past-tail point describes messages that
            // never were (torn write). Such a point is ignored: the full
            // history projects.
            .filter(|at| *at < self.history.len())
            .unwrap_or(0);
        let mut window = Vec::new();
        if boundary > 0 {
            // The newest summary text — a compaction that chains over an
            // older one replaces it entirely (ADR 0006: chained spans).
            if let Some((_, summary)) = self
                .compaction_points
                .iter()
                .zip(&self.compaction_summaries)
                .rfind(|(at, s)| **at == boundary && s.is_some())
            {
                window.push(ChatMessage::system(format!(
                    "Summary of the earlier conversation:\n{}",
                    summary.as_deref().unwrap_or_default()
                )));
            }
        }
        window.extend(self.history[boundary..].iter().cloned());
        window
    }
}

/// What a finished turn produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSummary {
    pub finish: FinishReason,
    pub tool_calls_made: u32,
    /// Usage observed on the turn's final chunk, if the endpoint sent any
    /// (hardening v1.5.1). The server layer turns this into a
    /// `TranscriptRecord::Usage`; the loop itself stays I/O-free (ADR 0001).
    pub usage: Option<Usage>,
}

/// Resolves once cancellation is requested; parks forever if the sender is
/// gone (no further cancel can ever arrive).
async fn wait_for_cancel(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            pending::<()>().await;
        }
    }
}

/// The loop for one session's LLM conversation.
pub struct AgentLoop {
    llm: LlmClient,
    tools: Arc<dyn ToolCaller>,
    system: String,
    tool_defs: Vec<ToolDef>,
    /// Wire name `server__tool` → MCP qualified `server/tool`.
    tool_map: BTreeMap<String, String>,
    /// Harness-native tools (bare names), checked before `tool_map`.
    native_tools: Vec<Arc<dyn NativeTool>>,
    max_turns: u32,
    /// Same-tool streak guard (hardening v1.5.1): after this many
    /// consecutive rounds requesting the identical tool-call set, the turn
    /// is cut with `FinishReason::LoopGuard`. `None` disables the guard.
    same_tool_streak_guard: Option<u32>,
    /// Model-card sampling parameters (ADR 0015) riding on every request.
    request_params: Option<crate::llm::RequestParams>,
    /// Scanned skill descriptions; `<skill>Name</skill>` at the head of
    /// the turn's first assistant message loads the matching body
    /// (ADR 0004 — zero tools, the model just writes the tag).
    /// `post_tool_use` hook command (ADR 0012): may rewrite tool results
    /// before they enter history. `None` = disabled.
    post_tool_use: Option<String>,
    /// `on_turn_end` hook command (ADR 0012): observe-only, fires when the
    /// turn resolves (any finish reason). `None` = disabled.
    on_turn_end: Option<String>,
    /// Per-hook wall-clock cap, seconds (from `[hooks] timeout_secs`).
    hook_timeout_secs: u64,
    skills: Vec<crate::skills::SkillDescription>,
    /// Diff-watch root (the session cwd): when set, file-changing tool
    /// calls get their target files snapshotted before execution and
    /// compared after, so the ACP client can render a diff. `None`
    /// disables the whole mechanism (no reads, no diffs).
    diff_watch_root: Option<std::path::PathBuf>,
    /// Wire names (`server__tool`) whose MCP `readOnlyHint` annotation is
    /// `true` — file snapshots are pointless for them.
    read_only_tools: std::collections::BTreeSet<String>,
}

/// Re-exported for consumers of [`TurnEvent::ToolCallFinished`].
pub use crate::llm::diff_watch::FileDiff;

impl AgentLoop {
    /// Sampling parameters from the model card (ADR 0015): they ride on
    /// every request this loop makes. `None` = endpoint defaults.
    pub fn with_request_params(mut self, params: crate::llm::RequestParams) -> Self {
        self.request_params = Some(params);
        self
    }

    pub fn new(llm: LlmClient, tools: Arc<dyn ToolCaller>, system: String) -> Self {
        Self {
            llm,
            tools,
            system,
            request_params: None,
            post_tool_use: None,
            on_turn_end: None,
            hook_timeout_secs: 10,
            tool_defs: Vec::new(),
            tool_map: BTreeMap::new(),
            native_tools: Vec::new(),
            max_turns: 32,
            same_tool_streak_guard: None,
            skills: Vec::new(),
            diff_watch_root: None,
            read_only_tools: std::collections::BTreeSet::new(),
        }
    }

    /// Registers the skills loadable via the `<skill>` tag convention.
    pub fn with_skills(mut self, skills: Vec<crate::skills::SkillDescription>) -> Self {
        self.skills = skills;
        self
    }

    /// Model-visible tool definitions, in registration order (native
    /// tools first, then the MCP catalog). Read by tests/introspection.
    pub fn tool_defs(&self) -> &[ToolDef] {
        &self.tool_defs
    }

    /// Registers a harness-native tool (see [`NativeTool`]). Its
    /// `ToolDef` is prepended to the model-visible list on
    /// [`Self::with_catalog`]; execution dispatches by bare name before
    /// the MCP map is consulted.
    pub fn with_native_tool(mut self, tool: Arc<dyn NativeTool>) -> Self {
        self.tool_defs.push(ToolDef {
            ty: FunctionType::Function,
            function: ToolDefFn {
                name: tool.name().to_string(),
                description: Some(tool.description().to_string()),
                parameters: tool.parameters(),
            },
        });
        self.native_tools.push(tool);
        self
    }

    /// Sets the tool catalog offered to the model: every tool becomes
    /// `server__tool` on the wire (double underscore: one string, no clash
    /// with OpenAI-style dotted naming).
    pub fn with_catalog(mut self, catalog: &crate::mcp::ToolCatalog) -> Self {
        self.tool_defs.clear();
        self.tool_map.clear();
        for entry in catalog.entries() {
            let qualified = format!("{}/{}", entry.server, entry.tool.name);
            let wire_name = format!("{}__{}", entry.server, entry.tool.name);
            let parameters =
                serde_json::to_value(&*entry.tool.input_schema).unwrap_or(serde_json::Value::Null);
            self.tool_defs.push(ToolDef {
                ty: FunctionType::Function,
                function: ToolDefFn {
                    name: wire_name.clone(),
                    description: entry.tool.description.as_ref().map(|d| d.to_string()),
                    parameters,
                },
            });
            self.tool_map.insert(wire_name.clone(), qualified);
            if entry
                .tool
                .annotations
                .as_ref()
                .and_then(|a| a.read_only_hint)
                .unwrap_or(false)
            {
                self.read_only_tools.insert(wire_name);
            }
        }
        self
    }

    /// Enables diff reconstruction for file-changing tool calls: candidate
    /// files (from the call arguments, resolved against `root`) are
    /// snapshotted before execution and compared after; the change travels
    /// on [`TurnEvent::ToolCallFinished`] as a
    /// [`FileDiff`](super::diff_watch::FileDiff). Fail-open: any snapshot
    /// read error simply means no diff, never a turn error.
    pub fn with_diff_watch(mut self, root: std::path::PathBuf) -> Self {
        self.diff_watch_root = Some(root);
        self
    }

    /// [`Self::with_diff_watch`], gated by the `[diff] enabled` config:
    /// `false` leaves the whole mechanism off (no reads, no diffs).
    pub fn with_diff_watch_if(mut self, enabled: bool, root: std::path::PathBuf) -> Self {
        if enabled {
            self.diff_watch_root = Some(root);
        } else {
            self.diff_watch_root = None;
        }
        self
    }

    /// Overrides the runaway-loop guard (default 32 LLM round trips).
    pub fn with_max_turns(mut self, max_turns: u32) -> Self {
        self.max_turns = max_turns;
        self
    }

    /// Sets the same-tool streak guard (hardening v1.5.1): after `n`
    /// consecutive rounds with the identical tool-call request set, the
    /// turn is cut with a system note in history.
    pub fn with_same_tool_streak_guard(mut self, n: u32) -> Self {
        self.same_tool_streak_guard = Some(n);
        self
    }

    /// Sets the `post_tool_use` hook command (ADR 0012): run after each
    /// tool result; a valid `{"result": ...}` response replaces the
    /// result. `None` = disabled (fail-open everywhere).
    pub fn with_post_tool_use(mut self, command: Option<String>) -> Self {
        self.post_tool_use = command;
        self
    }

    /// Sets the `on_turn_end` hook command (ADR 0012): observe-only, fires
    /// with the stop reason when the turn resolves CLEANLY (an errored
    /// turn — spawn/provider failures — does not fire it). `None` = disabled.
    pub fn with_on_turn_end(mut self, command: Option<String>) -> Self {
        self.on_turn_end = command;
        self
    }

    /// Per-hook wall-clock cap (from `[hooks] timeout_secs`).
    pub fn with_hook_timeout_secs(mut self, secs: u64) -> Self {
        self.hook_timeout_secs = secs;
        self
    }

    /// Runs one user prompt to completion, streaming events on `events` and
    /// asking `permissions` for every tool call (decisions arrive on the
    /// paired sender; a closed channel or cancellation denies).
    ///
    /// Cancellation unwinds the turn into a clean `Stop` summary.
    /// Runs the turn; on resolution, fires the `on_turn_end` hook (ADR
    /// 0012) with the stop reason. Observe-only: the hook's output is
    /// ignored and a failing hook never changes the turn result.
    pub async fn run_turn(
        &self,
        session: &mut SessionState,
        user_text: &str,
        events: mpsc::Sender<TurnEvent>,
        permissions: mpsc::Receiver<PermissionDecision>,
        cancel: watch::Receiver<bool>,
    ) -> Result<TurnSummary, super::LlmError> {
        let summary = self
            .run_turn_inner(session, user_text, events, permissions, cancel)
            .await;
        if let (Some(command), Ok(res)) = (&self.on_turn_end, &summary) {
            let reason = format!("{:?}", res.finish);
            let event = serde_json::json!({
                "event": "on_turn_end",
                "stop_reason": reason,
            });
            let command = command.clone();
            let timeout = std::time::Duration::from_secs(self.hook_timeout_secs);
            // spawn_blocking: see the post_tool_use call site.
            let fired = tokio::task::spawn_blocking(move || {
                crate::hooks::run_hook(&command, &event, timeout)
            })
            .await
            .unwrap_or_else(|_| {
                tracing::warn!("on_turn_end hook task panicked — ignored");
                None
            });
            if fired.is_none() {
                tracing::warn!("on_turn_end hook failed — ignored (observe-only)");
            }
        }
        summary
    }

    /// Continues the previous turn WITHOUT pushing a new user message:
    /// the history already holds the context (an interrupted turn's tail,
    /// or a clean end the user wants extended), and another round runs
    /// over the existing window. Backs the `/continue` slash command —
    /// inserting a literal "continue" into the transcript would spend
    /// tokens restating context the window already carries.
    pub async fn run_turn_continued(
        &self,
        session: &mut SessionState,
        events: mpsc::Sender<TurnEvent>,
        permissions: mpsc::Receiver<PermissionDecision>,
        cancel: watch::Receiver<bool>,
    ) -> Result<TurnSummary, super::LlmError> {
        self.run_turn_inner(session, "", events, permissions, cancel)
            .await
    }

    async fn run_turn_inner(
        &self,
        session: &mut SessionState,
        user_text: &str,
        events: mpsc::Sender<TurnEvent>,
        mut permissions: mpsc::Receiver<PermissionDecision>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<TurnSummary, super::LlmError> {
        if !user_text.is_empty() {
            session.history.push(ChatMessage::user(user_text));
        }

        let mut tool_calls_made: u32 = 0;
        // Last usage seen across the turn's rounds (hardening v1.5.1).
        let mut usage: Option<Usage> = None;
        // Same-tool streak guard state: canonical signature of the last
        // round's requested tool-call set, and how many consecutive rounds
        // have carried it (hardening v1.5.1).
        let mut last_signature: Option<String> = None;
        let mut streak_count: u32 = 0;
        // `<skill>` detection applies to the turn's first assistant
        // message only (ADR 0004).
        let mut first_assistant_message = true;

        for _round in 0..self.max_turns {
            if *cancel.borrow_and_update() {
                return Ok(TurnSummary {
                    finish: FinishReason::Stop,
                    tool_calls_made,
                    usage,
                });
            }

            let mut messages = vec![ChatMessage::system(self.system.clone())];
            // The projection (ADR 0006): after a compaction the request
            // carries summary + kept tail, not the full history. One
            // definition on SessionState — replay and tests read it too.
            messages.extend(session.window());
            let req = ChatRequest::new(self.llm.model_name().to_string(), messages);
            let req = match &self.request_params {
                Some(p) => req.with_params(*p),
                None => req,
            };
            let req = if self.tool_defs.is_empty() {
                req
            } else {
                let mut req = req;
                req.tools = Some(self.tool_defs.clone());
                req
            };

            let (assistant_text, requested, round_finish, round_usage) =
                self.stream_round(&req, &events, &mut cancel).await?;
            if round_usage.is_some() {
                usage = round_usage;
            }

            if *cancel.borrow_and_update() {
                // Cancel fired mid-stream: keep any partial text, stop clean.
                if !assistant_text.is_empty() {
                    session.history.push(ChatMessage::assistant(assistant_text));
                }
                return Ok(TurnSummary {
                    finish: FinishReason::Stop,
                    tool_calls_made,
                    usage,
                });
            }

            if requested.is_empty() {
                // Skill-tag convention: `<skill>Name</skill>` at the head
                // of the turn's first assistant message injects the body
                // and continues the turn; the tag text itself stays in the
                // transcript and the stream (ADR 0004).
                if first_assistant_message {
                    first_assistant_message = false;
                    if let Some(skill_message) = self.skill_continuation(&assistant_text) {
                        session.history.push(ChatMessage::assistant(assistant_text));
                        session.history.push(skill_message);
                        continue;
                    }
                }
                session.history.push(ChatMessage::assistant(assistant_text));
                let finish = round_finish.unwrap_or(FinishReason::Stop);
                let _ = events.send(TurnEvent::TurnDone(finish)).await;
                return Ok(TurnSummary {
                    finish,
                    tool_calls_made,
                    usage,
                });
            }

            // Assistant asked for tools: record the ask, execute each.
            session
                .history
                .push(ChatMessage::assistant_with_tool_calls(requested.clone()));

            // Streak guard (hardening v1.5.1): a canonical signature of
            // this round's requested calls; identical consecutive rounds
            // mean the model is stuck. The canonical form sorts by wire
            // name so per-round ordering cannot mask an identical request.
            let signature = {
                let mut names: Vec<String> =
                    requested.iter().map(|c| c.function.name.clone()).collect();
                names.sort();
                let args: Vec<String> = requested
                    .iter()
                    .map(|c| canonical_args(&c.function.arguments))
                    .collect();
                format!("{names:?} {args:?}")
            };
            if Some(&signature) == last_signature.as_ref() {
                streak_count += 1;
            } else {
                last_signature = Some(signature);
                streak_count = 1;
            }
            if let Some(limit) = self.same_tool_streak_guard
                && streak_count > limit
            {
                // Cut: `limit` identical rounds were allowed to run; this
                // request is the (limit+1)-th, and executing it would only
                // repeat the loop. A system note explains the cut so the
                // model sees why its tool call never ran (and the client's
                // next prompt continues from an explained stop).
                let note = format!(
                    "The loop guard stopped this turn: the same tool \
                     call has been requested {streak_count} times in a \
                     row with identical arguments. If you have already \
                     completed the task, summarize the result; \
                     otherwise change your approach."
                );
                session.history.push(ChatMessage::system(note));
                let _ = events
                    .send(TurnEvent::TurnDone(FinishReason::LoopGuard))
                    .await;
                return Ok(TurnSummary {
                    finish: FinishReason::LoopGuard,
                    tool_calls_made,
                    usage,
                });
            }

            for call in &requested {
                let _ = events
                    .send(TurnEvent::ToolCallStarted {
                        call_id: call.id.clone(),
                        name: call.function.name.clone(),
                        args_pretty: pretty_arguments(&call.function.arguments),
                    })
                    .await;

                // Native tools are read-only by contract: no permission
                // query, no client round-trip.
                let decision = if self
                    .native_tools
                    .iter()
                    .any(|t| t.name() == call.function.name)
                {
                    PermissionDecision::Allow
                } else {
                    self.ask_permission(call, &events, &mut permissions, &mut cancel)
                        .await
                };
                let tool_message = match decision {
                    PermissionDecision::Deny => ChatMessage::tool(
                        call.id.clone(),
                        r#"{"error":"denied by user"}"#.to_string(),
                    ),
                    PermissionDecision::Allow => {
                        let args =
                            serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                                .unwrap_or(serde_json::Value::Null);
                        // Diff watch: snapshot candidate files before the
                        // call touches them. Read-only tools are skipped —
                        // their calls cannot change files by contract.
                        let snapshot = match (
                            &self.diff_watch_root,
                            self.read_only_tools.contains(&call.function.name),
                        ) {
                            (Some(root), false) => {
                                let candidates = super::diff_watch::candidate_paths(&args, root);
                                Some(super::diff_watch::snapshot(&candidates).await)
                            }
                            _ => None,
                        };
                        // Native tools first (bare names cannot collide
                        // with `server__tool` wire names). They skip
                        // progress streaming: no MCP server to report it.
                        let native = self
                            .native_tools
                            .iter()
                            .find(|t| t.name() == call.function.name);
                        let call_id = call.id.clone();
                        let output = match native {
                            Some(tool) => tool.call(args).await,
                            None => {
                                let qualified = self
                                    .tool_map
                                    .get(call.function.name.as_str())
                                    .cloned()
                                    .ok_or_else(|| McpError::UnknownTool {
                                        name: call.function.name.clone(),
                                    });
                                match qualified {
                                    Ok(qualified) => {
                                        // Progress deltas stream to the client as
                                        // they land: the sync callback forwards each
                                        // one with `try_send` (capacity-bounded, so a
                                        // burst beyond the buffer drops live chunks —
                                        // the final result still carries the full
                                        // output, only the display degrades). No
                                        // concurrent drain needed: try_send never
                                        // awaits, and the events channel consumer (the
                                        // ACP pump / test watcher) is independent.
                                        let events_for_deltas = events.clone();
                                        self.tools
                                            .call_streaming(
                                                &qualified,
                                                args,
                                                Box::new(move |delta: String| {
                                                    let _ = events_for_deltas.try_send(
                                                        TurnEvent::ToolCallProgress {
                                                            call_id: call_id.clone(),
                                                            delta,
                                                        },
                                                    );
                                                }),
                                            )
                                            .await
                                    }
                                    Err(error) => Err(error),
                                }
                            }
                        };
                        // A failed tool call is model-visible content, not a
                        // loop error: the model reads the text and decides.
                        let output = output.unwrap_or_else(|error| ToolOutput {
                            text: format!("tool error: {error}"),
                            is_error: true,
                        });
                        tool_calls_made += 1;
                        // Diff watch: compare the snapshots against the
                        // post-call disk state; each real change becomes a
                        // FileDiff on the finished event. First change wins
                        // for the event field — multi-file calls are rare,
                        // and the full per-file detail lives in the tool's
                        // own output text anyway.
                        let mut reconstructed = None;
                        if let Some(snapshot) = &snapshot {
                            for (path, before) in snapshot {
                                if let Some(diff) =
                                    super::diff_watch::diff_for(path, before.as_ref()).await
                                {
                                    reconstructed = Some(diff);
                                    break;
                                }
                            }
                        }
                        let _ = events
                            .send(TurnEvent::ToolCallFinished {
                                call_id: call.id.clone(),
                                output: output.clone(),
                                diff: reconstructed,
                            })
                            .await;
                        // `post_tool_use` hook (ADR 0012): the rewritten
                        // result is what enters history AND the transcript
                        // — the model never sees the original. Fail-open:
                        // spawn failure, timeout, or a response without a
                        // valid "result" field keeps the original. The
                        // hook is I/O (ADR 0001 exception: it runs in the
                        // spawned turn task, never on the dispatch loop).
                        let final_text = if let Some(command) = &self.post_tool_use {
                            let event = serde_json::json!({
                                "event": "post_tool_use",
                                "tool": call.function.name,
                                "arguments": call.function.arguments,
                                "result": output.text,
                                "is_error": output.is_error,
                            });
                            let command_for_hook = command.clone();
                            let event = event.clone();
                            let timeout = std::time::Duration::from_secs(self.hook_timeout_secs);
                            // AGENTS.md: no blocking I/O inside the tokio
                            // context — the sync runner parks its worker
                            // for up to `timeout`.
                            match tokio::task::spawn_blocking(move || {
                                crate::hooks::run_hook(&command_for_hook, &event, timeout)
                            })
                            .await
                            .unwrap_or_else(|_| {
                                tracing::warn!("hook task panicked — fail-open");
                                None
                            }) {
                                // Empty stdout on exit 0 is the classic
                                // misconfiguration (a bell/notify script
                                // reused as post_tool_use): blanking every
                                // tool result silently would lose all tool
                                // output — fail-open with the original.
                                Some(out) if out.is_empty() => {
                                    tracing::warn!(
                                        %command,
                                        "hook returned empty output — keeping the original result"
                                    );
                                    output.text
                                }
                                Some(out) => {
                                    match serde_json::from_str::<serde_json::Value>(&out) {
                                        Ok(v) => {
                                            match v.get("result") {
                                                Some(r) => match r.as_str() {
                                                    Some(s) => s.to_string(),
                                                    // Non-string result (an
                                                    // object): serialize it so
                                                    // the model still sees it.
                                                    None => r.to_string(),
                                                },
                                                // Valid JSON without a "result"
                                                // field: original passes.
                                                None => {
                                                    tracing::warn!(
                                                        %command,
                                                        "hook JSON has no \"result\" field — keeping the original"
                                                    );
                                                    output.text
                                                }
                                            }
                                        }
                                        // Not JSON (plain text echo): treat the
                                        // whole output as the rewritten result.
                                        Err(_) => out,
                                    }
                                }
                                None => output.text,
                            }
                        } else {
                            output.text
                        };
                        // Injection hygiene (spec 2026-11-20): untrusted
                        // tool text enters history FRAMED as data — bidi/
                        // zero-width stripped, `<tool-data>` markers around
                        // it, inner close-tags escaped (the system prompt's
                        // framing contract points here). The ACP client's
                        // ToolCallFinished above deliberately carries the
                        // ORIGINAL text: humans see truth, the model sees
                        // the frame.
                        let framed_text = crate::injection::frame_tool_result(&final_text);
                        ChatMessage::tool(call.id.clone(), framed_text)
                    }
                };
                session.history.push(tool_message);
            }
            // Next round: the model sees the tool results.
        }

        // max_turns exhausted without a natural stop: signal MaxTurnRequests
        // so the client sees the loop was cut, not a clean end (the ACP
        // StopReason has an exact variant for this).
        let _ = events
            .send(TurnEvent::TurnDone(FinishReason::MaxTurnRequests))
            .await;
        Ok(TurnSummary {
            finish: FinishReason::MaxTurnRequests,
            tool_calls_made,
            usage,
        })
    }

    /// If `assistant_text` begins with `<skill>Name</skill>` naming a
    /// registered skill, returns the system-role message carrying the
    /// skill body for the continuation round. Any I/O failure degrades to
    /// no continuation (the turn just ends).
    fn skill_continuation(&self, assistant_text: &str) -> Option<ChatMessage> {
        let rest = assistant_text.strip_prefix("<skill>")?;
        let (name, remainder) = rest.split_once("</skill>")?;
        if name.is_empty() {
            return None;
        }
        let skill = self.skills.iter().find(|s| s.name == name)?;
        let body = crate::skills::load_body(skill).ok()?;
        let mut message = String::from("The user loaded the skill `");
        message.push_str(name);
        message.push_str("`. Follow its instructions:\n\n");
        message.push_str(&body.body_markdown);
        if !remainder.is_empty() {
            message.push_str("\n\nThe rest of your message was: ");
            message.push_str(remainder);
        }
        Some(ChatMessage::system(message))
    }

    /// Streams one LLM round: text deltas out as events, tool-call fragments
    /// accumulated by index. Returns the accumulated text, the completed
    /// tool-call requests, the round's finish reason if one arrived, and the
    /// usage the round observed (hardening v1.5.1).
    async fn stream_round(
        &self,
        req: &ChatRequest,
        events: &mpsc::Sender<TurnEvent>,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<
        (
            String,
            Vec<ToolCallReq>,
            Option<FinishReason>,
            Option<Usage>,
        ),
        super::LlmError,
    > {
        let mut stream = self.llm.stream_chat(req).await?;

        let mut text = String::new();
        // index → (id, name, arguments): id+name arrive first, argument
        // fragments dribble in across chunks.
        let mut calls: BTreeMap<u32, (Option<String>, Option<String>, String)> = BTreeMap::new();
        let mut finish_seen: Option<FinishReason> = None;

        loop {
            tokio::select! {
                _ = wait_for_cancel(cancel) => {
                    return Ok((text, Vec::new(), finish_seen, stream.last_usage()));
                }
                event = stream.next() => {
                    match event? {
                        None => break,
                        Some(ChatEvent::Done(reason)) => {
                            finish_seen = reason;
                            break;
                        }
                        Some(ChatEvent::Delta(delta)) => {
                            text.push_str(&delta);
                            let _ = events.send(TurnEvent::TextDelta(delta)).await;
                        }
                        Some(ChatEvent::ToolCallDelta { index, id, name_fragment, args_fragment }) => {
                            let entry = calls.entry(index).or_default();
                            if let Some(id) = id {
                                entry.0 = Some(id);
                            }
                            if let Some(name) = name_fragment {
                                entry.1.get_or_insert_with(String::new).push_str(&name);
                            }
                            if let Some(args) = args_fragment {
                                entry.2.push_str(&args);
                            }
                        }
                    }
                }
            }
        }

        let requested = calls
            .into_values()
            .filter_map(|(id, name, arguments)| {
                let name = name?;
                Some(ToolCallReq {
                    id: id.unwrap_or_else(|| format!("call_{}", nanos())),
                    ty: FunctionType::Function,
                    function: FunctionCall { name, arguments },
                })
            })
            .collect();

        Ok((text, requested, finish_seen, stream.last_usage()))
    }

    /// Asks for permission to run `call`. The query rides the events
    /// channel; the decision arrives on `permissions` (closed channel →
    /// Deny; cancellation → Deny without waiting).
    async fn ask_permission(
        &self,
        call: &ToolCallReq,
        events: &mpsc::Sender<TurnEvent>,
        permissions: &mut mpsc::Receiver<PermissionDecision>,
        cancel: &mut watch::Receiver<bool>,
    ) -> PermissionDecision {
        // Wire name `server__tool` → (server, tool) for the query.
        let (server, tool) = match call.function.name.split_once("__") {
            Some((server, tool)) => (server.to_string(), tool.to_string()),
            None => (call.function.name.clone(), String::new()),
        };
        let _ = events
            .send(TurnEvent::PermissionQuery(PermissionQuery {
                server,
                tool,
                call_id: call.id.clone(),
            }))
            .await;

        tokio::select! {
            _ = wait_for_cancel(cancel) => PermissionDecision::Deny,
            decision = permissions.recv() => {
                decision.unwrap_or(PermissionDecision::Deny)
            }
        }
    }
}

fn pretty_arguments(arguments: &str) -> String {
    serde_json::from_str::<serde_json::Value>(arguments)
        .map(|value| serde_json::to_string_pretty(&value).unwrap_or_default())
        .unwrap_or_else(|_| arguments.to_string())
}

/// Canonicalizes a tool-call argument string for streak comparison:
/// re-serialized JSON so key order and whitespace cannot mask (or fake) an
/// identical request. Unparseable arguments compare as their raw string.
fn canonical_args(arguments: &str) -> String {
    serde_json::from_str::<serde_json::Value>(arguments)
        .map(|value| serde_json::to_string(&value).unwrap_or_default())
        .unwrap_or_else(|_| arguments.to_string())
}

fn nanos() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}
