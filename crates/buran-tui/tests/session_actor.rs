//! Session actor tests (plan Task 3) on the hclient mock transport —
//! same seam as Task 2; the real-hub round trip stays in
//! `acp_http_spike.rs`. The actor is fed wire-shaped frames through
//! `HttpAcpTransport::with_client`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use buran_tui::session_actor::{ActorEvent, SessionCommand, SessionHandle};
use buran_tui::transport::HttpAcpTransport;

fn sse(frames: Vec<String>) -> http::Response<Vec<&'static str>> {
    // Leak the strings: the mock needs 'static frames.
    let leaked: Vec<&'static str> = frames
        .into_iter()
        .map(|s| Box::leak(s.into_boxed_str()) as &'static str)
        .collect();
    http::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(leaked)
        .unwrap()
}

fn accepted() -> http::Response<&'static str> {
    http::Response::builder().status(202).body("").unwrap()
}

fn data(msg: serde_json::Value) -> String {
    format!("data: {msg}\n\n")
}

fn transport_with(mock: hclient::mock::MockTransport) -> Arc<HttpAcpTransport> {
    Arc::new(HttpAcpTransport::with_client(
        hclient::Client::builder(mock).build().unwrap(),
        "http://127.0.0.1:1".to_string(),
        "conn-1".to_string(),
    ))
}

fn session_new_response(session_id: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0", "id": 1,
        "result": { "sessionId": session_id }
    })
}

#[tokio::test]
async fn ready_arrives_with_hub_session_id() {
    let m = hclient::mock::MockTransport::new();
    // Order matters (FIFO): the session stream opens BEFORE session/new's
    // POST, so queue [SSE(session/new response)] then [202].
    m.push_response_frames(sse(vec![data(session_new_response("sess-7"))]));
    m.push_response(accepted());
    let t = transport_with(m);
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);

    let handle = SessionHandle::start(
        t,
        PathBuf::from("/tmp"),
        None,
        tx,
        buran_tui::session_actor::StartMode::New,
    )
    .await
    .expect("start");
    let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("event in time")
        .expect("channel open");
    match ev {
        ActorEvent::Ready { session_id } => assert_eq!(session_id, "sess-7"),
        other => panic!("expected Ready, got {other:?}"),
    }
    handle.kill().await;
}

#[tokio::test]
async fn initial_prompt_sent_only_after_ready() {
    let m = hclient::mock::MockTransport::new();
    // Queue order = connection-open order on the mock's FIFO:
    // 1. session/new's response rides the CONNECTION stream (no sessionId
    //    in params) — the transport opens it before the POST;
    // 2. the session/new POST ack;
    // 3. the prompt's response: session/prompt params DO carry sessionId,
    //    so it opens the session stream — one SSE per open connection;
    // 4. the prompt POST ack.
    m.push_response_frames(sse(vec![data(session_new_response("sess-9"))]));
    m.push_response(accepted());
    m.push_response_frames(sse(vec![data(serde_json::json!({
        "jsonrpc": "2.0", "id": 2,
        "result": { "stopReason": "end_turn" }
    }))]));
    m.push_response(accepted());
    let t = transport_with(m.clone());
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);

    let handle = SessionHandle::start(
        t,
        PathBuf::from("/tmp"),
        Some("do work".into()),
        tx,
        buran_tui::session_actor::StartMode::New,
    )
    .await
    .expect("start");

    // Ready first...
    match rx.recv().await.expect("event") {
        ActorEvent::Ready { .. } => {}
        other => panic!("expected Ready first, got {other:?}"),
    }
    // The prompt is sent only after Ready: give the actor a moment, then
    // assert the POST order from the mock's recording.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let posted: Vec<String> = m
        .requests()
        .into_iter()
        .filter(|r| r.method == http::Method::POST)
        .map(|r| r.body.text().unwrap_or("").to_string())
        .collect();
    let new_pos = posted
        .iter()
        .position(|b| b.contains("session/new"))
        .expect("session/new posted");
    let prompt_pos = posted
        .iter()
        .position(|b| b.contains("session/prompt"))
        .expect("prompt posted");
    assert!(
        new_pos < prompt_pos,
        "prompt must post after session/new: {posted:?}"
    );
    let prompt_body = posted
        .iter()
        .find(|b| b.contains("session/prompt"))
        .unwrap();
    assert!(
        prompt_body.contains("do work"),
        "initial prompt text rides session/prompt"
    );
    handle.kill().await;
}

#[tokio::test]
async fn background_text_flows_as_client_text_event() {
    let m = hclient::mock::MockTransport::new();
    // One connection-SSE batch carries session/new's response AND the
    // live update (the actor's notification subscription reads from
    // every open stream's fan-out), then the POST ack.
    m.push_response_frames(sse(vec![
        data(session_new_response("sess-3")),
        // A streamed agent chunk, wire shape from the real hub.
        data(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-3",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "hello" }
                }
            }
        })),
    ]));
    m.push_response(accepted());
    let t = transport_with(m);
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let handle = SessionHandle::start(
        t,
        PathBuf::from("/tmp"),
        None,
        tx,
        buran_tui::session_actor::StartMode::New,
    )
    .await
    .expect("start");
    let mut got_text = None;
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Some(ActorEvent::Ready { .. })) => {}
            Ok(Some(ActorEvent::Client(buran_tui::acp_client::ClientEvent::Text(s)))) => {
                got_text = Some(s);
                break;
            }
            Ok(Some(other)) => panic!("unexpected event {other:?}"),
            _ => break,
        }
    }
    assert_eq!(got_text.as_deref(), Some("hello"));
    handle.kill().await;
}

#[tokio::test]
async fn permission_question_surfaces_and_answer_resolves() {
    let m = hclient::mock::MockTransport::new();
    // Queue order: one connection-SSE batch (session/new's response AND
    // the agent's permission REQUEST), then the POST acks. The
    // permission answer routes to an already-open stream, so no further
    // SSE batch is needed.
    m.push_response_frames(sse(vec![
        data(session_new_response("sess-4")),
        data(serde_json::json!({
            "jsonrpc": "2.0", "id": "perm-1",
            "method": "session/request_permission",
            "params": {
                "sessionId": "sess-4",
                "options": [
                    { "optionId": "allow-once", "name": "Allow", "kind": "allow_once" },
                    { "optionId": "reject-once", "name": "Reject", "kind": "reject_once" }
                ],
                "toolCall": { "toolCallId": "t1", "title": "write file" }
            }
        })),
    ]));
    m.push_response(accepted()); // session/new POST ack
    // Opening the session stream for the answer POST (its params carry
    // sessionId): one empty SSE + the answer POST ack. The mock's queue
    // is FIFO on connection opens, so the SSE must precede the 202.
    m.push_response_frames(sse(vec![]));
    m.push_response(accepted()); // the permission answer POST ack
    let t = transport_with(m.clone());
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let handle = SessionHandle::start(
        t,
        PathBuf::from("/tmp"),
        None,
        tx,
        buran_tui::session_actor::StartMode::New,
    )
    .await
    .expect("start");

    // Skip to the Question event.
    let mut question = None;
    for _ in 0..3 {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Some(ActorEvent::Client(q @ buran_tui::acp_client::ClientEvent::Question(_)))) => {
                question = Some(q);
                break;
            }
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        }
    }
    let Some(buran_tui::acp_client::ClientEvent::Question(mut q)) = question else {
        panic!("permission question never surfaced");
    };
    assert_eq!(q.title(), "write file");
    q.answer(buran_tui::acp_client::Answer::Allow);

    // The answer must ride a POST carrying a JSON-RPC RESPONSE to the
    // agent's request id: no `method`, `result` with the selected
    // outcome (a Request-shaped answer never resolves the agent's ask —
    // the server routes responses only).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let answer = loop {
        let posted = m.requests();
        let found = posted.iter().find_map(|r| {
            let body = r.body.text()?;
            if r.method == http::Method::POST && !body.contains("\"method\"") {
                serde_json::from_str::<serde_json::Value>(body).ok()
            } else {
                None
            }
        });
        if let Some(v) = found {
            break v;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("no JSON-RPC response POST within 2s");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(answer["id"], "perm-1", "answers the agent's request id");
    assert_eq!(answer["result"]["outcome"]["optionId"], "allow-once");
    handle.kill().await;
}

#[tokio::test]
async fn prompt_round_trip_yields_turn_end() {
    let m = hclient::mock::MockTransport::new();
    m.push_response_frames(sse(vec![data(session_new_response("sess-pt"))]));
    m.push_response(accepted());
    // Session stream (opened by the prompt request): the turn response.
    m.push_response_frames(sse(vec![data(serde_json::json!({
        "jsonrpc": "2.0", "id": 2,
        "result": { "stopReason": "end_turn" }
    }))]));
    m.push_response(accepted());
    let t = transport_with(m);
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let handle = SessionHandle::start(
        t,
        PathBuf::from("/tmp"),
        None,
        tx,
        buran_tui::session_actor::StartMode::New,
    )
    .await
    .expect("start");
    match rx.recv().await {
        Some(ActorEvent::Ready { .. }) => {}
        other => panic!("expected Ready, got {other:?}"),
    }
    handle.send(SessionCommand::Prompt("go".into()));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut turn_ended = false;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(ActorEvent::TurnEnded)) => {
                turn_ended = true;
                break;
            }
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    assert!(
        turn_ended,
        "TurnEnded must arrive after the prompt response"
    );
    handle.kill().await;
}

#[tokio::test]
async fn stream_open_failure_yields_exactly_one_failed() {
    // A TERMINAL stream failure: the prompt's session-stream GET answers
    // with a non-SSE body (open/decode error). The actor reports exactly
    // one Failed and ends — no spin. (A plain idle close is NOT
    // terminal: the next request reopens the stream.)
    let m = hclient::mock::MockTransport::new();
    m.push_response_frames(sse(vec![data(session_new_response("sess-5"))]));
    m.push_response(accepted()); // session/new POST ack
    m.push_response(
        http::Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body("{}")
            .unwrap(),
    ); // session stream GET: not SSE
    m.push_response(accepted()); // the prompt POST ack
    let t = transport_with(m);
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let handle = SessionHandle::start(
        t,
        PathBuf::from("/tmp"),
        Some("go".into()),
        tx,
        buran_tui::session_actor::StartMode::New,
    )
    .await
    .expect("start");
    let mut failed = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(ActorEvent::Failed(_))) => failed += 1,
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        }
    }
    assert_eq!(failed, 1, "exactly one Failed, got {failed}");
    handle.kill().await;
}
