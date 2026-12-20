//! Startup-resume tests (plan Task 4) on the hclient mock transport —
//! the same seam as Tasks 2–3. `load_session` must turn a rejected
//! `session/load` into an Error row (never a silent empty tab, Review
//! Focus 4), and a successful one must replay the hub's UserMessageChunk
//! notifications into the slot view as user-styled entries.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use buran_tui::manager::{SessionManager, SessionStatus};
use buran_tui::transport::HttpAcpTransport;
use buran_tui::ui::Entry;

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

fn transport_with(mock: hclient::mock::MockTransport) -> Arc<HttpAcpTransport> {
    Arc::new(HttpAcpTransport::with_client(
        hclient::Client::builder(mock).build().unwrap(),
        "http://127.0.0.1:1".to_string(),
        "conn-1".to_string(),
    ))
}

/// Drains events with a per-event timeout: the mock streams close after
/// their batch, so an unbounded count would hang.
async fn pump(manager: &mut SessionManager, budget_ms: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(budget_ms);
    while tokio::time::timeout_at(deadline, manager.poll_event())
        .await
        .map(|r| r.is_some())
        .unwrap_or(false)
    {}
}

#[tokio::test]
async fn resume_failure_reports_error_not_empty_tab() {
    // The hub rejects session/load with a JSON-RPC error naming the cause
    // (the mux's AlreadyLive shape, session_mux.rs).
    let m = hclient::mock::MockTransport::new();
    m.push_response_frames(sse(vec![data(serde_json::json!({
        "jsonrpc": "2.0", "id": 1,
        "error": { "code": -32000, "message": "session 'x' is already live" }
    }))]));
    m.push_response(accepted());
    let mut manager = SessionManager::with_transports(vec![transport_with(m)]);
    manager
        .load_session("x", PathBuf::from("/p"))
        .await
        .expect("slot created even on load failure");
    let entries = manager.entries();
    assert!(
        matches!(&entries[0].status, SessionStatus::Error(msg) if msg.contains("already live")),
        "the slot must be an Error row carrying the hub message: {:?}",
        entries[0].status
    );
}

#[tokio::test]
async fn successful_load_replays_user_turns_into_the_view() {
    // The load response AND the replayed user turn ride the session
    // stream; the replay arrives as a user_message_chunk notification
    // (wire shape the hub mux forwards verbatim from the agent).
    let m = hclient::mock::MockTransport::new();
    m.push_response_frames(sse(vec![
        data(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": "x", "update": {
                "sessionUpdate": "user_message_chunk",
                "content": { "type": "text", "text": "prior turn" }
            }}
        })),
        data(serde_json::json!({
            "jsonrpc": "2.0", "id": 1,
            "result": { "sessionId": "x", "restored": true }
        })),
    ]));
    m.push_response(accepted());
    let mut manager = SessionManager::with_transports(vec![transport_with(m)]);
    manager
        .load_session("x", PathBuf::from("/p"))
        .await
        .expect("slot created");
    pump(&mut manager, 2000).await;
    let view = manager.slot_view(0).expect("view exists");
    assert!(
        view.entries
            .iter()
            .any(|e| matches!(e, Entry::User(t) if t.contains("prior turn"))),
        "replayed user turns must land as user-styled entries: {:?}",
        view.entries
    );
    assert_eq!(
        manager.entries()[0].id.as_deref(),
        Some("x"),
        "the loaded id becomes the slot's session id"
    );
}

#[tokio::test]
async fn attach_mode_without_http_base_errors_with_actionable_wording() {
    // Attach mode (`--hub`): no hub_base, an attached socket only. The
    // Error row must name the limitation and the user's way out — not
    // developer jargon about transport seams.
    let mut manager = SessionManager::attach_sockets(vec![std::path::PathBuf::from("/tmp/x.sock")]);
    manager
        .load_session("x", PathBuf::from("/p"))
        .await
        .expect("slot created");
    let entries = manager.entries();
    assert!(
        matches!(&entries[0].status, SessionStatus::Error(msg)
            if msg.contains("attach mode cannot open new or resumed sessions yet")
                && msg.contains("without --hub")),
        "attach-mode wording must be user-actionable: {:?}",
        entries[0].status
    );
}
