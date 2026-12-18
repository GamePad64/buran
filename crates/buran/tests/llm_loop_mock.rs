//! Agent loop over a scripted mock LLM: text → tool call → tool result →
//! final text, with permission and cancellation paths.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use buran_agent::llm::LlmClient;
use buran_agent::llm::loop_::{AgentLoop, PermissionDecision, SessionState, ToolCaller, TurnEvent};
use buran_agent::mcp::{McpError, ToolOutput};
use buran_core::config::{ApiKey, ProviderConfig};
use buran_core::llm::types::{FinishReason, Role};
use hclient::mock::MockTransport;

fn provider() -> ProviderConfig {
    ProviderConfig {
        name: "test-provider".into(),
        base_url: "http://mock.test/v1".into(),
        model: "test-model".into(),
        api_key: ApiKey::Explicit("sk-test".into()),
        context_window: None,
    }
}

fn sse(frames: Vec<&'static str>) -> http::Response<Vec<&'static str>> {
    http::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(frames)
        .unwrap()
}

/// Stub ToolCaller counting real calls; returns "file body".
#[derive(Default)]
struct StubCaller {
    real_calls: AtomicUsize,
}

impl ToolCaller for StubCaller {
    fn call<'a>(
        &'a self,
        _qualified: &str,
        _args: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, McpError>> + Send + 'a>> {
        self.real_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(ToolOutput {
            text: "file body".into(),
            is_error: false,
        })))
    }
}

fn text_chunk(text: &str) -> String {
    format!(r#"{{"choices":[{{"delta":{{"content":"{text}"}}}}]}}"#)
}

fn tool_call_chunks() -> &'static str {
    concat!(
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs__read","arguments":"{\"pa"}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"x\"}"}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        "\n\n",
        "data: [DONE]\n\n",
    )
}

fn stop_chunk(text: &str) -> &'static str {
    concat!(
        r#"data: {"choices":[{"delta":{"content":"REPLACED"}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        "\n\n",
        "data: [DONE]\n\n",
    )
    .replace("REPLACED", text)
    .leak() as &'static str
}

#[tokio::test]
async fn full_turn_text_tool_then_final_text() {
    let m = hclient::mock::MockTransport::new();
    // Turn 1: one response = text, tool call (arguments split across
    // chunks), finish_reason tool_calls, [DONE].
    let turn1 = format!(
        "data: {}\n\n{}",
        text_chunk("Let me check."),
        tool_call_chunks()
    );
    m.push_response_frames(sse(vec![Box::leak(turn1.into_boxed_str())]));
    // Turn 2: final text, stop.
    m.push_response_frames(sse(vec![stop_chunk("Done: contents here")]));

    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let tools = Arc::new(StubCaller::default());
    // Catalog entry matching the scripted tool call: server "fs", tool
    // "read" → wire name fs__read.
    let entry = buran_agent::mcp::ToolEntry {
        server: "fs".into(),
        tool: buran_agent::mcp::McpTool::new("read", "read a file", serde_json::Map::new()),
    };
    let loop_ = AgentLoop::new(llm, tools.clone(), "be helpful".to_string())
        .with_catalog(&buran_agent::mcp::ToolCatalog::new(vec![entry]));
    let mut session = SessionState::default();

    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
    let (perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
    let cancel_rx = tokio_util::sync::CancellationToken::new();

    // Server-side watcher: answers permission queries found in events, and
    // records the full event sequence for assertions.
    let answer = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(ev) = events_rx.recv().await {
            if let TurnEvent::PermissionQuery(q) = &ev {
                assert_eq!(q.server, "fs");
                assert_eq!(q.tool, "read");
                let _ = perm_tx.send(PermissionDecision::Allow).await;
            }
            seen.push(ev);
        }
        seen
    });

    let summary = loop_
        .run_turn(&mut session, "read the file", events_tx, perm_rx, cancel_rx)
        .await
        .unwrap();
    let got = answer.await.unwrap();

    assert!(
        matches!(&got[0], TurnEvent::TextDelta(t) if t == "Let me check."),
        "events: {got:?}"
    );
    assert!(
        matches!(&got[1], TurnEvent::ToolCallStarted { name, .. } if name == "fs__read"),
        "events: {got:?}"
    );
    assert!(
        matches!(&got[2], TurnEvent::PermissionQuery(q) if q.server == "fs" && q.tool == "read"),
        "events: {got:?}"
    );
    assert!(
        matches!(&got[3], TurnEvent::ToolCallFinished { output, .. } if output.text == "file body"),
        "events: {got:?}"
    );
    assert!(
        matches!(&got[4], TurnEvent::TextDelta(t) if t == "Done: contents here"),
        "events: {got:?}"
    );
    assert!(
        matches!(got.last(), Some(TurnEvent::TurnDone(FinishReason::Stop))),
        "events: {got:?}"
    );
    assert_eq!(summary.tool_calls_made, 1);
    assert_eq!(tools.real_calls.load(Ordering::SeqCst), 1);

    // History: user, assistant(tool_calls), tool(result), assistant(final).
    assert_eq!(session.history.len(), 4, "{:?}", session.history);
    assert_eq!(summary.finish, FinishReason::Stop);
}

#[tokio::test]
async fn denied_tool_never_calls_backend() {
    let m = hclient::mock::MockTransport::new();
    // Tool call, then a final answer produced after the denial result.
    m.push_response_frames(sse(vec![tool_call_chunks()]));
    m.push_response_frames(sse(vec![stop_chunk("Cannot read")]));

    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let tools = Arc::new(StubCaller::default());
    let loop_ = AgentLoop::new(llm, tools.clone(), "be helpful".to_string());
    let mut session = SessionState::default();

    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
    let (perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
    let cancel_rx = tokio_util::sync::CancellationToken::new();

    // Server-side watcher: deny every query seen in the event stream.
    let answer = tokio::spawn(async move {
        while let Some(ev) = events_rx.recv().await {
            if matches!(ev, TurnEvent::PermissionQuery(_)) {
                let _ = perm_tx.send(PermissionDecision::Deny).await;
            }
        }
    });

    let summary = loop_
        .run_turn(&mut session, "read the file", events_tx, perm_rx, cancel_rx)
        .await
        .unwrap();
    answer.abort();

    assert_eq!(
        tools.real_calls.load(Ordering::SeqCst),
        0,
        "denied call must not run"
    );
    assert_eq!(summary.tool_calls_made, 0);
    let tool_msg = session
        .history
        .iter()
        .find(|msg| msg.tool_call_id.as_deref() == Some("c1"))
        .expect("denial tool result in history");
    assert!(
        tool_msg.content.as_deref().unwrap_or("").contains("denied"),
        "{tool_msg:?}"
    );
}

#[tokio::test]
async fn cancel_stops_turn_gracefully() {
    let m = hclient::mock::MockTransport::new();
    m.push_response_frames(sse(vec![Box::leak(
        format!("data: {}\n\n", text_chunk("Let me check.")).into_boxed_str(),
    )]));

    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let tools = Arc::new(StubCaller::default());
    let loop_ = AgentLoop::new(llm, tools, "be helpful".to_string());
    let mut session = SessionState::default();

    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
    let (_perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
    let cancel_tx = tokio_util::sync::CancellationToken::new();
    let cancel_rx = cancel_tx.child_token();

    // Fire cancel when the first delta arrives.
    let watcher = tokio::spawn(async move {
        while let Some(ev) = events_rx.recv().await {
            if matches!(ev, TurnEvent::TextDelta(_)) {
                cancel_tx.cancel();
            }
        }
    });

    let summary = loop_
        .run_turn(&mut session, "read the file", events_tx, perm_rx, cancel_rx)
        .await
        .unwrap_or_else(|e| panic!("cancel must be graceful, got: {e}"));
    watcher.abort();

    assert_eq!(
        summary.finish,
        FinishReason::Stop,
        "cancel maps to a clean Stop"
    );
}

/// Usage arriving on the final chunk must surface in the turn summary
/// (hardening v1.5.1: the server appends `TranscriptRecord::Usage` from it).
#[tokio::test]
async fn usage_on_final_chunk_reaches_turn_summary() {
    let m = hclient::mock::MockTransport::new();
    m.push_response_frames(sse(vec![Box::leak(
        concat!(
            r#"data: {"choices":[{"delta":{"content":"hi"}}]}"#,
            "\n\n",
            r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":4,"total_tokens":15}}"#,
            "\n\n",
            "data: [DONE]\n\n",
        )
        .to_string()
        .into_boxed_str(),
    )]));

    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let loop_ = AgentLoop::new(
        llm,
        Arc::new(StubCaller::default()),
        "be helpful".to_string(),
    );
    let mut session = SessionState::default();

    let (events_tx, events_rx) = tokio::sync::mpsc::channel(64);
    let (_perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
    let cancel_rx = tokio_util::sync::CancellationToken::new();
    drop(events_rx);

    let summary = loop_
        .run_turn(&mut session, "hi", events_tx, perm_rx, cancel_rx)
        .await
        .unwrap();

    let usage = summary.usage.expect("usage must reach the summary");
    assert_eq!(usage.prompt_tokens, 11);
    assert_eq!(usage.completion_tokens, 4);
    assert_eq!(usage.total_tokens, 15);
}

/// No usage chunk → summary usage stays None (nothing recorded).
#[tokio::test]
async fn no_usage_chunk_leaves_summary_usage_none() {
    let m = hclient::mock::MockTransport::new();
    m.push_response_frames(sse(vec![stop_chunk("plain")]));

    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let loop_ = AgentLoop::new(
        llm,
        Arc::new(StubCaller::default()),
        "be helpful".to_string(),
    );
    let mut session = SessionState::default();

    let (events_tx, events_rx) = tokio::sync::mpsc::channel(64);
    let (_perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
    let cancel_rx = tokio_util::sync::CancellationToken::new();
    drop(events_rx);

    let summary = loop_
        .run_turn(&mut session, "hi", events_tx, perm_rx, cancel_rx)
        .await
        .unwrap();

    assert!(summary.usage.is_none(), "no usage chunk → no usage");
}

/// The same tool with identical arguments, requested round after round, is
/// a runaway loop: after N identical consecutive rounds the streak guard
/// cuts the turn with `FinishReason::LoopGuard`, leaves a system note the
/// model sees on resume, and does not execute call N+1.
#[tokio::test]
async fn same_tool_streak_guard_cuts_after_n_identical_rounds() {
    let m = hclient::mock::MockTransport::new();
    // Five identical rounds of fs__read {"path":"x"}; the guard must cut
    // after 4 (threshold), so round 5's response is never consumed.
    for _ in 0..5 {
        m.push_response_frames(sse(vec![tool_call_chunks()]));
    }

    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let tools = Arc::new(StubCaller::default());
    let entry = buran_agent::mcp::ToolEntry {
        server: "fs".into(),
        tool: buran_agent::mcp::McpTool::new("read", "read a file", serde_json::Map::new()),
    };
    let loop_ = AgentLoop::new(llm, tools.clone(), "be helpful".to_string())
        .with_catalog(&buran_agent::mcp::ToolCatalog::new(vec![entry]))
        .with_same_tool_streak_guard(4);
    let mut session = SessionState::default();

    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
    let (perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
    let cancel_rx = tokio_util::sync::CancellationToken::new();

    // Auto-allow everything so the only thing that can stop the turn is
    // the guard.
    let answer = tokio::spawn(async move {
        while let Some(ev) = events_rx.recv().await {
            if let TurnEvent::PermissionQuery(_) = &ev {
                let _ = perm_tx.send(PermissionDecision::Allow).await;
            }
        }
    });

    let summary = loop_
        .run_turn(&mut session, "read the file", events_tx, perm_rx, cancel_rx)
        .await
        .unwrap();
    answer.abort();

    assert_eq!(
        summary.finish,
        FinishReason::LoopGuard,
        "streak guard must cut the turn"
    );
    assert_eq!(
        tools.real_calls.load(Ordering::SeqCst),
        4,
        "the cut round's calls must not execute"
    );
    let last = session.history.last().expect("history not empty");
    assert_eq!(last.role, Role::System, "cut note is a system message");
    assert!(
        last.content.as_deref().unwrap_or("").contains("loop guard"),
        "note must explain the cut: {last:?}"
    );
}

/// The threshold is the builder's argument: guard(2) cuts on the request
/// that would be the 3rd identical round — two run, the third never does.
#[tokio::test]
async fn streak_guard_threshold_is_configurable() {
    let m = hclient::mock::MockTransport::new();
    for _ in 0..4 {
        m.push_response_frames(sse(vec![tool_call_chunks()]));
    }

    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let tools = Arc::new(StubCaller::default());
    let entry = buran_agent::mcp::ToolEntry {
        server: "fs".into(),
        tool: buran_agent::mcp::McpTool::new("read", "read a file", serde_json::Map::new()),
    };
    let loop_ = AgentLoop::new(llm, tools.clone(), "be helpful".to_string())
        .with_catalog(&buran_agent::mcp::ToolCatalog::new(vec![entry]))
        .with_same_tool_streak_guard(2);
    let mut session = SessionState::default();

    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
    let (perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
    let cancel_rx = tokio_util::sync::CancellationToken::new();

    let answer = tokio::spawn(async move {
        while let Some(ev) = events_rx.recv().await {
            if let TurnEvent::PermissionQuery(_) = &ev {
                let _ = perm_tx.send(PermissionDecision::Allow).await;
            }
        }
    });

    let summary = loop_
        .run_turn(&mut session, "read the file", events_tx, perm_rx, cancel_rx)
        .await
        .unwrap();
    answer.abort();

    assert_eq!(summary.finish, FinishReason::LoopGuard);
    assert_eq!(
        tools.real_calls.load(Ordering::SeqCst),
        2,
        "guard(2) allows exactly two identical rounds"
    );
}

/// Review Focus #2 (hardening v1.5.1): a tool call with the same
/// qualified name but *different* arguments must NOT extend the streak —
/// alternating `fs__read {"path":"x"}` / `fs__read {"path":"y"}` rounds
/// are legitimate work, the guard must not cut until `threshold`
/// *identical* rounds repeat, which never happens here.
#[tokio::test]
async fn streak_guard_ignores_tool_calls_with_differing_args() {
    let m = hclient::mock::MockTransport::new();
    // Alternate args every round: {"path":"x"}, {"path":"y"}, ...
    for path in ["x", "y", "x", "y", "x", "y"] {
        let chunks = concat!(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs__read","arguments":"{\"pa"}}]}}]}"#,
            "\n\n",
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"REPLACED_ME\"}"}}]}}]}"#,
            "\n\n",
            r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "\n\n",
            "data: [DONE]\n\n",
        )
        .replace("REPLACED_ME", path)
        .leak() as &'static str;
        m.push_response_frames(sse(vec![chunks]));
    }
    // Rounds 7-11: identical {"path":"x"} repeats — the 4 identical
    // rounds run, the 5th (round 11) is cut.
    for _ in 0..5 {
        m.push_response_frames(sse(vec![tool_call_chunks()]));
    }

    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let tools = Arc::new(StubCaller::default());
    let entry = buran_agent::mcp::ToolEntry {
        server: "fs".into(),
        tool: buran_agent::mcp::McpTool::new("read", "read file", serde_json::Map::new()),
    };
    let loop_ = AgentLoop::new(llm, tools.clone(), "be helpful".to_string())
        .with_catalog(&buran_agent::mcp::ToolCatalog::new(vec![entry]))
        .with_same_tool_streak_guard(4);
    let mut session = SessionState::default();
    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
    let (perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
    let cancel_rx = tokio_util::sync::CancellationToken::new();
    let answer = tokio::spawn(async move {
        while let Some(ev) = events_rx.recv().await {
            if let TurnEvent::PermissionQuery(_) = &ev {
                let _ = perm_tx.send(PermissionDecision::Allow).await;
            }
        }
    });
    let summary = loop_
        .run_turn(&mut session, "read files", events_tx, perm_rx, cancel_rx)
        .await
        .unwrap();
    answer.abort();

    // The 6 alternating rounds are distinct signatures (x/y alternate:
    // the streak resets to 1 every round), so all six execute. The
    // identical {"path":"x"} rounds 7-10 build the streak to 4 and all
    // execute; round 11 (the 5th identical) is cut: 10 calls total.
    assert_eq!(summary.finish, FinishReason::LoopGuard);
    assert_eq!(
        tools.real_calls.load(Ordering::SeqCst),
        10,
        "alternating-arg rounds must all execute; only the 5th identical round is cut"
    );
}

mod hooks_tests {
    //! `post_tool_use` hook wiring (ADR 0012): the tool result the hook
    //! rewrites is what enters history AND the next LLM request; a broken
    //! hook fails open with the original.

    use super::*;
    use buran_agent::llm::loop_::{PermissionDecision, SessionState, TurnEvent};

    fn tool_call_frame() -> &'static str {
        concat!(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs__read","arguments":"{}"}}]}},{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "\n\ndata: [DONE]\n\n"
        )
    }

    async fn hooked_turn(hook_command: &str) -> String {
        // Mock LLM: round 1 = tool call; round 2 = plain answer.
        let m = MockTransport::new();
        let frames1 = format!("data: {}\n\n{}", text_chunk(""), tool_call_frame());
        let frames2 = format!(
            "data: {}\n\n{}",
            text_chunk("done answering"),
            stop_chunk("done answering")
        );
        m.push_response_frames(sse(vec![Box::leak(frames1.into_boxed_str())]));
        m.push_response_frames(sse(vec![Box::leak(frames2.into_boxed_str())]));
        let m2 = m.clone();

        let caller = StubCaller {
            real_calls: AtomicUsize::new(0),
        };

        let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
        let (perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
        let cancel_rx = tokio_util::sync::CancellationToken::new();
        let answerer = tokio::spawn(async move {
            while let Some(ev) = events_rx.recv().await {
                if let TurnEvent::PermissionQuery(_) = &ev {
                    let _ = perm_tx.send(PermissionDecision::Allow).await;
                }
            }
        });

        // Catalog entry matching the scripted tool call (wire name fs__read).
        let entry = buran_agent::mcp::ToolEntry {
            server: "fs".into(),
            tool: buran_agent::mcp::McpTool::new("read", "read a file", serde_json::Map::new()),
        };
        // The hook: a real `sh -c` process rewriting the JSON "result"
        // field — exactly the contract the loop consumes.
        // serde_json emits no spaces after colons — the sed must match
        // the wire shape exactly. "none" disables the hook (fail-open path).
        let hook = if hook_command == "none" {
            None
        } else {
            Some(r#"sed 's/"result":"file body"/"result":"file body-HOOKED"/'"#.to_string())
        };
        let loop_ = AgentLoop::new(
            LlmClient::with_transport(
                provider(),
                hclient::Client::builder(m2.clone()).build().unwrap(),
            ),
            Arc::new(caller),
            "be helpful".to_string(),
        )
        .with_catalog(&buran_agent::mcp::ToolCatalog::new(vec![entry]))
        .with_post_tool_use(hook);
        let mut session = SessionState::default();
        let _summary = loop_
            .run_turn(&mut session, "use the tool", events_tx, perm_rx, cancel_rx)
            .await
            .unwrap();
        answerer.abort();

        // The tool result + hook outcome live in session history; the
        // next request body is captured by the mock.
        let requests = m.requests();
        requests
            .last()
            .and_then(|r| r.body.text().map(|s| s.to_string()))
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn rewritten_result_reaches_the_next_request() {
        let body = hooked_turn("sed").await;
        assert!(
            body.contains("-HOOKED"),
            "the hook-rewritten result rides the next request: {body}"
        );
    }

    #[tokio::test]
    async fn broken_hook_fails_open_with_the_original() {
        let body = hooked_turn("none").await;
        assert!(
            body.contains("file body"),
            "fail-open keeps the original: {body}"
        );
        assert!(!body.contains("-HOOKED"), "no rewrite happened: {body}");
    }
}

mod on_turn_end_tests {
    use super::*;

    #[tokio::test]
    async fn on_turn_end_fires_with_stop_reason_and_failing_hook_is_harmless() {
        // A real hook writing the event to a file we can check.
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker.json");
        let hook = format!("cat >> {}", marker.display());

        let m = MockTransport::new();
        let frames = format!(
            "data: {}\n\n{}",
            text_chunk("plain answer"),
            stop_chunk("plain answer")
        );
        m.push_response_frames(sse(vec![Box::leak(frames.into_boxed_str())]));
        let m2 = m.clone();

        let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
        let (perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
        let cancel_rx = tokio_util::sync::CancellationToken::new();
        let answerer = tokio::spawn(async move {
            while let Some(ev) = events_rx.recv().await {
                if let TurnEvent::PermissionQuery(_) = &ev {
                    let _ = perm_tx.send(PermissionDecision::Allow).await;
                }
            }
        });

        let loop_ = AgentLoop::new(
            LlmClient::with_transport(
                provider(),
                hclient::Client::builder(m2.clone()).build().unwrap(),
            ),
            Arc::new(StubCaller::default()),
            "be helpful".to_string(),
        )
        .with_on_turn_end(Some(hook));
        let mut session = SessionState::default();
        let summary = loop_
            .run_turn(&mut session, "hi", events_tx, perm_rx, cancel_rx)
            .await
            .unwrap();
        answerer.abort();
        assert_eq!(summary.finish, FinishReason::Stop);

        let recorded = std::fs::read_to_string(&marker).expect("hook fired, file written");
        assert!(
            recorded.contains("on_turn_end") && recorded.contains("Stop"),
            "the stop reason reached the hook: {recorded}"
        );

        // A failing hook changes nothing.
        let m = MockTransport::new();
        let frames = format!("data: {}\n\n{}", text_chunk("second"), stop_chunk("second"));
        m.push_response_frames(sse(vec![Box::leak(frames.into_boxed_str())]));
        let m2 = m.clone();
        let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
        let (perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
        let cancel_rx = tokio_util::sync::CancellationToken::new();
        let answerer = tokio::spawn(async move {
            while let Some(ev) = events_rx.recv().await {
                if let TurnEvent::PermissionQuery(_) = &ev {
                    let _ = perm_tx.send(PermissionDecision::Allow).await;
                }
            }
        });
        let loop_ = AgentLoop::new(
            LlmClient::with_transport(
                provider(),
                hclient::Client::builder(m2.clone()).build().unwrap(),
            ),
            Arc::new(StubCaller::default()),
            "be helpful".to_string(),
        )
        .with_on_turn_end(Some("definitely-not-a-command-xyz".into()));
        let mut session = SessionState::default();
        let summary = loop_
            .run_turn(&mut session, "hi", events_tx, perm_rx, cancel_rx)
            .await
            .unwrap();
        answerer.abort();
        assert_eq!(
            summary.finish,
            FinishReason::Stop,
            "failing hook is harmless"
        );
    }
}

mod hooks_edge_tests {
    use super::*;

    #[tokio::test]
    async fn empty_stdout_exit0_hook_fails_open_original_result_kept() {
        // A silent exit-0 hook (bell script reused as post_tool_use, or
        // an rtk with nothing to say) must NOT blank the tool result —
        // the reviewer's Critical: "" rewrote every result silently.
        let m = MockTransport::new();
        // One tool call round, then answer.
        let call = concat!(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs__read","arguments":"{}"}}]}},{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "\n\ndata: [DONE]\n\n"
        );
        m.push_response_frames(sse(vec![Box::leak(call.into())]));
        let frames2 = format!("data: {}\n\n{}", text_chunk("done"), stop_chunk("done"));
        m.push_response_frames(sse(vec![Box::leak(frames2.into_boxed_str())]));
        let m2 = m.clone();

        let caller = Arc::new(StubCaller::default());
        let entry = buran_agent::mcp::ToolEntry {
            server: "fs".into(),
            tool: buran_agent::mcp::McpTool::new("read", "read a file", serde_json::Map::new()),
        };
        let loop_ = AgentLoop::new(
            LlmClient::with_transport(
                provider(),
                hclient::Client::builder(m2.clone()).build().unwrap(),
            ),
            caller,
            "be helpful".to_string(),
        )
        .with_catalog(&buran_agent::mcp::ToolCatalog::new(vec![entry]))
        // Silent exit-0 hook.
        .with_post_tool_use(Some("true".into()));

        let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
        let (perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
        let cancel_rx = tokio_util::sync::CancellationToken::new();
        let answerer = tokio::spawn(async move {
            while let Some(ev) = events_rx.recv().await {
                if let TurnEvent::PermissionQuery(_) = &ev {
                    let _ = perm_tx.send(PermissionDecision::Allow).await;
                }
            }
        });
        let mut session = SessionState::default();
        let summary = loop_
            .run_turn(&mut session, "use the tool", events_tx, perm_rx, cancel_rx)
            .await
            .unwrap();
        answerer.abort();
        assert_eq!(summary.finish, FinishReason::Stop);

        // The tool result in history is NOT blanked. Framing (injection
        // hygiene) applies AFTER the hook, so fail-open means the
        // ORIGINAL text inside the data frame.
        let tool_msg = session
            .history
            .iter()
            .find(|m| m.role == Role::Tool)
            .expect("tool message in history");
        let content = tool_msg.content.as_deref().unwrap_or_default();
        assert!(
            content.contains("file body"),
            "empty-stdout exit-0 hook must fail-open with the original: {tool_msg:?}"
        );
        assert!(
            content.starts_with("<tool-data>") && content.ends_with("</tool-data>"),
            "the frame wraps the fail-open original: {content}"
        );
    }
}

/// ToolCaller that writes "after" into the file given under `path` in the
/// arguments — a stand-in for an MCP filesystem write tool.
struct FileWriterCaller;

impl ToolCaller for FileWriterCaller {
    fn call<'a>(
        &'a self,
        _qualified: &str,
        args: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, McpError>> + Send + 'a>> {
        Box::pin(async move {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .expect("test args carry a path");
            std::fs::write(path, "after").unwrap();
            Ok(ToolOutput {
                text: "wrote 5 bytes".into(),
                is_error: false,
            })
        })
    }
}

fn write_tool_chunks(path: &str) -> String {
    // `arguments` on the wire is a JSON-encoded string of JSON.
    let args = serde_json::json!({"path": path}).to_string();
    let call = serde_json::json!({
        "choices": [{"delta": {"tool_calls": [{
            "index": 0,
            "id": "c1",
            "function": {"name": "fs__write", "arguments": args},
        }]}}]
    });
    format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        text_chunk("writing."),
        call,
        r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#
    )
}

#[tokio::test]
async fn tool_call_that_changes_a_file_carries_a_diff() {
    let dir = std::env::temp_dir().join("buran-loop-diff-test");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("watched.txt");
    std::fs::write(&file, "before").unwrap();

    let m = hclient::mock::MockTransport::new();
    let turn1 = write_tool_chunks(file.to_str().unwrap());
    m.push_response_frames(sse(vec![Box::leak(turn1.into_boxed_str())]));
    m.push_response_frames(sse(vec![stop_chunk("Done")]));

    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let tools = Arc::new(FileWriterCaller);
    let entry = buran::mcp::ToolEntry {
        server: "fs".into(),
        // No annotations: a write-style tool, snapshots apply.
        tool: buran::mcp::McpTool::new("write", "write a file", serde_json::Map::new()),
    };
    let loop_ = AgentLoop::new(llm, tools.clone(), "be helpful".to_string())
        .with_catalog(&buran::mcp::ToolCatalog::new(vec![entry]))
        .with_diff_watch(dir.clone());
    let mut session = SessionState::default();

    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
    let (perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
    let cancel_rx = tokio_util::sync::CancellationToken::new();

    let answer = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(ev) = events_rx.recv().await {
            if let TurnEvent::PermissionQuery(_) = &ev {
                let _ = perm_tx.send(PermissionDecision::Allow).await;
            }
            seen.push(ev);
        }
        seen
    });

    loop_
        .run_turn(
            &mut session,
            "write the file",
            events_tx,
            perm_rx,
            cancel_rx,
        )
        .await
        .unwrap();
    let got = answer.await.unwrap();

    let finished = got
        .iter()
        .find_map(|ev| match ev {
            TurnEvent::ToolCallFinished { diff, .. } => diff.clone(),
            _ => None,
        })
        .expect("a file-changing tool call must carry a diff");
    assert_eq!(finished.path, file);
    assert_eq!(finished.before.as_deref(), Some("before"));
    assert_eq!(finished.after, "after");
}

#[tokio::test]
async fn read_only_tool_call_carries_no_diff() {
    let dir = std::env::temp_dir().join("buran-loop-diff-test-ro");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("ro.txt");
    std::fs::write(&file, "stable").unwrap();

    let m = hclient::mock::MockTransport::new();
    let turn1 = write_tool_chunks(file.to_str().unwrap());
    m.push_response_frames(sse(vec![Box::leak(turn1.into_boxed_str())]));
    m.push_response_frames(sse(vec![stop_chunk("Done")]));

    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let tools = Arc::new(FileWriterCaller);
    let mut tool = buran::mcp::McpTool::new("read", "read a file", serde_json::Map::new());
    tool.annotations = Some(rmcp::model::ToolAnnotations::default().read_only(true));
    let entry = buran::mcp::ToolEntry {
        server: "fs".into(),
        tool,
    };
    let loop_ = AgentLoop::new(llm, tools.clone(), "be helpful".to_string())
        .with_catalog(&buran::mcp::ToolCatalog::new(vec![entry]))
        .with_diff_watch(dir.clone());
    let mut session = SessionState::default();

    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
    let (perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
    let cancel_rx = tokio_util::sync::CancellationToken::new();

    let answer = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(ev) = events_rx.recv().await {
            if let TurnEvent::PermissionQuery(_) = &ev {
                let _ = perm_tx.send(PermissionDecision::Allow).await;
            }
            seen.push(ev);
        }
        seen
    });

    loop_
        .run_turn(&mut session, "read the file", events_tx, perm_rx, cancel_rx)
        .await
        .unwrap();
    let got = answer.await.unwrap();

    let any_diff = got
        .iter()
        .any(|ev| matches!(ev, TurnEvent::ToolCallFinished { diff: Some(_), .. }));
    assert!(
        !any_diff,
        "a read-only tool must not produce diffs, events: {got:?}"
    );
}

// ---- Native tool registry (design 2026-12-13) ----

use buran::llm::loop_::NativeTool;

/// Echo tool standing in for a real native tool: returns its configured
/// text for any arguments.
struct EchoTool {
    text: &'static str,
}

impl NativeTool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }
    fn description(&self) -> &str {
        "echoes a fixed text"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    fn call<'a>(
        &'a self,
        _args: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, McpError>> + Send + 'a>> {
        Box::pin(std::future::ready(Ok(ToolOutput {
            text: self.text.to_string(),
            is_error: false,
        })))
    }
}

fn native_call_chunks(name: &str) -> &'static str {
    let frame1 = format!(
        "data: {}",
        serde_json::json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "n1",
                        "function": {
                            "name": name,
                            "arguments": "{}",
                        }
                    }]
                }
            }]
        })
    );
    let frame2 = format!(
        "data: {}",
        serde_json::json!({
            "choices": [{
                "delta": {},
                "finish_reason": "tool_calls",
            }]
        })
    );
    format!("{frame1}\n\n{frame2}\n\ndata: [DONE]\n\n").leak() as &'static str
}

/// Collects the watcher task's events (test-local alias to keep call sites
/// short).
async fn answer_by_name(seen: tokio::task::JoinHandle<Vec<TurnEvent>>) -> Vec<TurnEvent> {
    seen.await.unwrap()
}

#[tokio::test]
async fn native_tool_dispatches_without_permission_query() {
    let m = MockTransport::new();
    m.push_response_frames(sse(vec![native_call_chunks("echo")]));
    m.push_response_frames(sse(vec![stop_chunk("all done")]));

    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let tools = Arc::new(StubCaller::default());
    let loop_ = AgentLoop::new(llm, tools, "sys".to_string())
        .with_native_tool(Arc::new(EchoTool { text: "native ran" }));
    let mut session = SessionState::default();

    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
    let (_perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
    let cancel_rx = tokio_util::sync::CancellationToken::new();

    let seen = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(ev) = events_rx.recv().await {
            seen.push(ev);
        }
        seen
    });

    let summary = loop_
        .run_turn(&mut session, "go", events_tx, perm_rx, cancel_rx)
        .await
        .unwrap();
    let got = answer_by_name(seen).await;

    // No PermissionQuery for native tools (read-only by contract).
    assert!(
        !got.iter()
            .any(|ev| matches!(ev, TurnEvent::PermissionQuery(_))),
        "native tool asked for permission: {got:?}"
    );
    assert!(
        matches!(&got[0], TurnEvent::ToolCallStarted { name, .. } if name == "echo"),
        "events: {got:?}"
    );
    assert!(
        matches!(&got[1], TurnEvent::ToolCallFinished { output, .. } if output.text == "native ran"),
        "events: {got:?}"
    );
    assert_eq!(summary.finish, FinishReason::Stop);
    assert_eq!(summary.tool_calls_made, 1);
    // History: user, assistant(tool_calls), tool(result), assistant(final).
    assert_eq!(session.history.len(), 4, "{:?}", session.history);
}

#[tokio::test]
async fn mcp_tools_still_route_after_native_registration() {
    let m = MockTransport::new();
    m.push_response_frames(sse(vec![tool_call_chunks()]));
    m.push_response_frames(sse(vec![stop_chunk("done")]));

    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let tools = Arc::new(StubCaller::default());
    let entry = buran::mcp::ToolEntry {
        server: "fs".into(),
        tool: buran::mcp::McpTool::new("read", "read a file", serde_json::Map::new()),
    };
    let loop_ = AgentLoop::new(llm, tools.clone(), "sys".to_string())
        .with_catalog(&buran::mcp::ToolCatalog::new(vec![entry]))
        .with_native_tool(Arc::new(EchoTool { text: "native ran" }));
    let mut session = SessionState::default();

    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
    let (perm_tx, perm_rx) = tokio::sync::mpsc::channel(8);
    let cancel_rx = tokio_util::sync::CancellationToken::new();

    let seen = tokio::spawn(async move {
        let mut seen = Vec::new();
        let perm_tx = perm_tx;
        while let Some(ev) = events_rx.recv().await {
            if let TurnEvent::PermissionQuery(_) = &ev {
                let _ = perm_tx.send(PermissionDecision::Allow).await;
            }
            seen.push(ev);
        }
        seen
    });

    let summary = loop_
        .run_turn(&mut session, "read it", events_tx, perm_rx, cancel_rx)
        .await
        .unwrap();
    let got = answer_by_name(seen).await;

    assert!(
        matches!(&got[0], TurnEvent::ToolCallStarted { name, .. } if name == "fs__read"),
        "events: {got:?}"
    );
    assert!(
        matches!(&got[1], TurnEvent::PermissionQuery(_)),
        "MCP tool lost its permission query: {got:?}"
    );
    assert_eq!(summary.tool_calls_made, 1);
    assert_eq!(tools.real_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn native_tool_defs_merge_with_catalog_in_tool_defs() {
    // The model must SEE the native tool: its ToolDef lands in the
    // loop's tool list alongside catalog entries — native first, then
    // catalog, a deterministic order.
    let m = MockTransport::new();
    let llm = LlmClient::with_transport(provider(), hclient::Client::builder(m).build().unwrap());
    let entry = buran::mcp::ToolEntry {
        server: "fs".into(),
        tool: buran::mcp::McpTool::new("read", "read a file", serde_json::Map::new()),
    };
    let loop_ = AgentLoop::new(llm, Arc::new(StubCaller::default()), "sys".to_string())
        .with_catalog(&buran::mcp::ToolCatalog::new(vec![entry]))
        .with_native_tool(Arc::new(EchoTool { text: "x" }));
    let names: Vec<&str> = loop_
        .tool_defs()
        .iter()
        .map(|d| d.function.name.as_str())
        .collect();
    assert_eq!(names, vec!["fs__read", "echo"], "defs: {names:?}");
}
