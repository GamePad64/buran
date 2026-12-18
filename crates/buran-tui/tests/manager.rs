//! SessionManager tests (plan Task 5) on the hclient mock transport —
//! the same seam as Tasks 2–3; real-hub coverage stays in the spike.

use std::path::{Path, PathBuf};
use std::time::Duration;

use buran_tui::manager::{SessionManager, SessionStatus};
use buran_tui::transport::HttpAcpTransport;

fn sse(frames: Vec<String>) -> http::Response<Vec<&'static str>> {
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

fn session_new_response(session_id: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0", "id": 1,
        "result": { "sessionId": session_id }
    })
}

/// A manager around mock transports (no real hub: `SessionManager::new`
/// takes a `HubProcess`, so tests build it via the mock seam constructor).
fn manager_with_mocks(mocks: Vec<hclient::mock::MockTransport>) -> SessionManager {
    let transports = mocks
        .into_iter()
        .map(|m| {
            std::sync::Arc::new(HttpAcpTransport::with_client(
                hclient::Client::builder(m).build().unwrap(),
                "http://127.0.0.1:1".to_string(),
                "conn-1".to_string(),
            ))
        })
        .collect();
    SessionManager::with_transports(transports)
}

/// Queue: conn SSE (session/new response + optional extras), then the
/// POST ack.
fn queue_session(mock: &hclient::mock::MockTransport, session_id: &str, extra: Vec<String>) {
    let mut frames = vec![data(session_new_response(session_id))];
    frames.extend(extra);
    mock.push_response_frames(sse(frames));
    mock.push_response(accepted());
}

/// Drains events with a per-event timeout: the mock streams close after
/// their batch, and a closed conn stream produces NO event by design, so
/// an unbounded count would hang waiting for events that never come.
async fn pump(manager: &mut SessionManager, n: usize) {
    for _ in 0..n {
        if tokio::time::timeout(Duration::from_millis(200), manager.poll_event())
            .await
            .map(|r| r.is_some())
            .unwrap_or(false)
        {
            continue;
        }
        break;
    }
}

#[tokio::test]
async fn background_turn_done_vs_focused_idle() {
    let m1 = hclient::mock::MockTransport::new();
    let m2 = hclient::mock::MockTransport::new();
    queue_session(&m1, "sess-a", vec![]);
    queue_session(&m2, "sess-b", vec![]);
    let mut mgr = manager_with_mocks(vec![m1.clone(), m2.clone()]);
    mgr.start_session(PathBuf::from("/p/a"), None)
        .await
        .unwrap();
    mgr.start_session(PathBuf::from("/p/b"), None)
        .await
        .unwrap();
    pump(&mut mgr, 4).await;
    mgr.set_focused(Some(0)); // session 0 is focused: turn-end keeps it Idle

    // Session 1 (background) streams text and ends its turn: its row
    // shows TurnDone while the focused session 0 stays Idle. The turn
    // end arrives as the prompt's JSON-RPC response with stopReason on
    // that session's stream; text rides as a session/update before it.
    // Transport pop is LIFO: session 0 = m2 (sess-b), session 1 = m1
    // (sess-a). The background session (1) is sess-a: its frames ride m1.
    m1.push_response_frames(sse(vec![
        data(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": "sess-a", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "..." } } }
        })),
        data(serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "result": { "stopReason": "end_turn" }
        })),
    ]));
    // The prompt's POST ack (its SSE batch was queued above).
    m1.push_response(accepted());
    mgr.prompt(1, "go");
    // Drain with a bounded pump (events: session 1 Streaming then
    // turn-end marker).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    // (A `while let Ok(Some(_))` would read cleaner, but the manager's
    // poll returns None on channel close and the deadline breaks the
    // loop either way — keep the explicit match for the trace points.)
    #[allow(clippy::while_let_loop)]
    loop {
        match tokio::time::timeout_at(deadline, mgr.poll_event()).await {
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    let entries = mgr.entries();
    assert_eq!(entries[0].status, SessionStatus::Idle, "focused stays Idle");
    assert_eq!(
        entries[1].status,
        SessionStatus::TurnDone,
        "background shows TurnDone"
    );

    // Permission badge: the actor surfaces the agent's request as a
    // Client(Question), and the manager maps it to AwaitingPermission.
    // The question rides the FIRST connection batch (a closed stream
    // delivers nothing — reopen happens only on the next request).
    let m3 = hclient::mock::MockTransport::new();
    m3.push_response_frames(sse(vec![
        data(session_new_response("sess-p")),
        data(serde_json::json!({
            "jsonrpc": "2.0", "id": "p1",
            "method": "session/request_permission",
            "params": { "sessionId": "sess-p", "options": [
                { "optionId": "allow-once", "name": "Allow", "kind": "allow_once" } ],
            "toolCall": { "toolCallId": "t", "title": "write" } }
        })),
    ]));
    m3.push_response(accepted());
    mgr.push_test_transport(std::sync::Arc::new(
        buran_tui::transport::HttpAcpTransport::with_client(
            hclient::Client::builder(m3).build().unwrap(),
            "http://127.0.0.1:1".to_string(),
            "conn-3".to_string(),
        ),
    ));
    mgr.start_session(PathBuf::from("/p/p"), None)
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    // (A `while let Ok(Some(_))` would read cleaner, but the manager's
    // poll returns None on channel close and the deadline breaks the
    // loop either way — keep the explicit match for the trace points.)
    #[allow(clippy::while_let_loop)]
    loop {
        match tokio::time::timeout_at(deadline, mgr.poll_event()).await {
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    let entries = mgr.entries();
    assert!(
        entries
            .iter()
            .any(|e| e.status == SessionStatus::AwaitingPermission),
        "a permission question badges its row: {entries:?}"
    );
}

#[tokio::test]
async fn kill_removes_entry_and_ends_actor() {
    let m1 = hclient::mock::MockTransport::new();
    queue_session(&m1, "sess-k", vec![]);
    let mut mgr = manager_with_mocks(vec![m1]);
    mgr.start_session(PathBuf::from("/p/k"), None)
        .await
        .unwrap();
    pump(&mut mgr, 2).await;
    assert_eq!(mgr.entries().len(), 1);
    mgr.kill(0).await;
    assert_eq!(mgr.entries().len(), 0, "killed entry is gone");
}

#[tokio::test]
async fn rename_overrides_title() {
    let m1 = hclient::mock::MockTransport::new();
    queue_session(&m1, "sess-r", vec![]);
    let mut mgr = manager_with_mocks(vec![m1]);
    mgr.start_session(
        PathBuf::from("/p/r"),
        Some("first user message here".into()),
    )
    .await
    .unwrap();
    pump(&mut mgr, 3).await;
    mgr.rename(0, "my name".into());
    assert_eq!(mgr.entries()[0].title.as_deref(), Some("my name"));
}

#[tokio::test]
async fn failed_maps_to_error_status_once() {
    // A terminal stream failure (the session stream GET answers with a
    // non-SSE body — an open/decode error, not a clean close): the
    // actor reports exactly one Failed, and the entry lands in Error —
    // no spin (plan Review Focus #3). A plain idle close is NOT
    // terminal by design: the next request reopens the stream.
    let m1 = hclient::mock::MockTransport::new();
    m1.push_response_frames(sse(vec![data(session_new_response("sess-f"))]));
    m1.push_response(accepted());
    // The prompt's session-stream GET gets a JSON body: not SSE.
    m1.push_response(
        http::Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body("{}")
            .unwrap(),
    );
    m1.push_response(accepted());
    let mut mgr = manager_with_mocks(vec![m1]);
    mgr.start_session(PathBuf::from("/p/f"), Some("go".into()))
        .await
        .unwrap();
    // Drain everything the fan produces (order between Ready and the
    // death events is racy): count Failed events under a deadline. The
    // loop must keep going on non-Failed events — a `while let` on the
    // Failed pattern exits on the first Ready.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut failed = 0;
    loop {
        match tokio::time::timeout_at(deadline, mgr.poll_event()).await {
            Ok(Some((_, buran_tui::session_actor::ActorEvent::Failed(_)))) => failed += 1,
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    assert_eq!(failed, 1, "exactly one Failed");
    let statuses: Vec<SessionStatus> = mgr.entries().into_iter().map(|e| e.status).collect();
    assert!(
        statuses
            .iter()
            .any(|s| matches!(s, SessionStatus::Error(_))),
        "Error status in the row: {statuses:?}"
    );
}

#[tokio::test]
async fn new_cwd_rejection_becomes_error_row() {
    // The hub rejects session/new with a JSON-RPC error naming the cwd.
    let m1 = hclient::mock::MockTransport::new();
    m1.push_response_frames(sse(vec![data(serde_json::json!({
        "jsonrpc": "2.0", "id": 1,
        "error": { "code": -32602, "message": "Invalid params", "data": { "error": "no such directory: /nope" } }
    }))]));
    m1.push_response(accepted());
    let mut mgr = manager_with_mocks(vec![m1]);
    mgr.start_session(PathBuf::from("/nope"), None)
        .await
        .unwrap_or_default();
    pump(&mut mgr, 4).await;
    let statuses: Vec<SessionStatus> = mgr.entries().into_iter().map(|e| e.status).collect();
    assert!(
        statuses
            .iter()
            .any(|s| matches!(s, SessionStatus::Error(text) if text.contains("/nope"))),
        "cwd rejection must surface in the row: {statuses:?}"
    );
}

#[tokio::test]
async fn groups_by_project_sorts_and_groups() {
    let mocks: Vec<_> = (0..3)
        .map(|_| hclient::mock::MockTransport::new())
        .collect();
    // sessions: two in /p/a, one in /p/b; insert out of order
    queue_session(&mocks[0], "s1", vec![]);
    queue_session(&mocks[1], "s2", vec![]);
    queue_session(&mocks[2], "s3", vec![]);
    let mut mgr = manager_with_mocks(mocks);
    mgr.start_session(PathBuf::from("/p/b"), None)
        .await
        .unwrap();
    mgr.start_session(PathBuf::from("/p/a"), None)
        .await
        .unwrap();
    mgr.start_session(PathBuf::from("/p/a"), None)
        .await
        .unwrap();
    // Exactly one event per session: Ready (conn-scope stream closure is
    // not an event by design). pump drains what is there, bounded.
    let mut pumped = 0;
    while pumped < 6 {
        match tokio::time::timeout(Duration::from_millis(200), mgr.poll_event()).await {
            Ok(Some(_)) => pumped += 1,
            _ => break,
        }
    }
    let groups = mgr.groups_by_project();
    let cwds: Vec<PathBuf> = groups.iter().map(|(c, _)| c.clone()).collect();
    let mut sorted = cwds.clone();
    sorted.sort();
    assert_eq!(cwds, sorted, "groups sorted by cwd");
    let a = groups
        .iter()
        .find(|(c, _)| *c == Path::new("/p/a"))
        .unwrap();
    assert_eq!(a.1.len(), 2, "two sessions under /p/a");
}
