//! Unit tests for the ACP-over-HTTP transport against `hclient-mock`
//! (plan Task 2). Wire facts come from the Task 1 spike verdict:
//! initialize answers inline; everything else 202s and answers on SSE.
//!
//! Mock contract note: the mock queue is FIFO and each queued response
//! is consumed by one *opened* connection. The transport opens an SSE
//! stream lazily (when the first request needs that scope), so tests
//! queue the SSE response first, then the 202 POST acks.

use buran_tui::transport::HttpAcpTransport;

fn sse_response(frames: Vec<&'static str>) -> http::Response<Vec<&'static str>> {
    http::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(frames)
        .unwrap()
}

fn transport_with(mock: hclient::mock::MockTransport) -> HttpAcpTransport {
    HttpAcpTransport::with_client(
        hclient::Client::builder(mock).build().unwrap(),
        "http://127.0.0.1:1".to_string(),
        "conn-1".to_string(),
    )
}

#[test]
fn with_client_carries_connection_id() {
    let t = transport_with(hclient::mock::MockTransport::new());
    assert_eq!(t.connection_id(), "conn-1");
}

#[tokio::test]
async fn request_correlates_responses_by_id() {
    let m = hclient::mock::MockTransport::new();
    // One session-scoped stream consumed by the lazy session reader, then
    // two 202 POST acks. Request ids are minted sequentially (1, 2 — no
    // initialize went through this seam); frames arrive REVERSED (2
    // first): correlation must not swap them.
    m.push_response_frames(sse_response(vec![
        "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"who\":\"second\"}}\n\n",
        "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"who\":\"first\"}}\n\n",
    ]));
    m.push_response(http::Response::builder().status(202).body("").unwrap());
    m.push_response(http::Response::builder().status(202).body("").unwrap());
    let t = transport_with(m);

    let p_first = t.request("session/prompt", serde_json::json!({"sessionId": "s"}));
    // Both share one session stream; the SSE frames arrive reversed
    // (id 2 first) — correlation must not swap them.
    let p_second = t.request("session/prompt", serde_json::json!({"sessionId": "s"}));
    let (r_first, r_second) = tokio::join!(p_first, p_second);
    assert_eq!(r_first.unwrap()["who"], "first");
    assert_eq!(r_second.unwrap()["who"], "second");
}

#[tokio::test]
async fn notifications_fan_out_and_responses_do_not_leak_into_them() {
    let m = hclient::mock::MockTransport::new();
    m.push_response_frames(sse_response(vec![
        // Response first (id 1 — the only request minted), then a
        // notification: only the notification may reach the fan-out.
        "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n",
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{}}\n\n",
    ]));
    m.push_response(http::Response::builder().status(202).body("").unwrap());
    let t = transport_with(m);
    let mut sub = t.notifications();
    let _ = t
        .request("session/prompt", serde_json::json!({"sessionId": "s"}))
        .await;
    let got = sub.recv().await.expect("notification");
    assert_eq!(got["method"], "session/update");
}

#[tokio::test]
async fn stream_error_resolves_pending_with_err() {
    let m = hclient::mock::MockTransport::new();
    m.push_response_frames_then_error(
        sse_response(vec![]),
        hclient::Error::new(
            hclient::ErrorKind::Body,
            std::io::Error::other("stream dead"),
        ),
    );
    m.push_response(http::Response::builder().status(202).body("").unwrap());
    let t = transport_with(m);
    let mut sub = t.notifications();
    let r = t
        .request("session/prompt", serde_json::json!({"sessionId": "s"}))
        .await;
    assert!(r.is_err(), "pending must fail when the stream errors");
    // The failure is also announced on the fan-out so status watchers
    // see the transport died.
    let got = sub.recv().await.expect("failure notification");
    assert!(got.get("buranTransportError").is_some());
}

#[tokio::test]
async fn agent_request_frames_never_resolve_pending_by_id_collision() {
    let m = hclient::mock::MockTransport::new();
    // The agent's permission REQUEST carries id 1 — the same value the
    // client's own first request will mint. Shape, not id, must decide
    // the demux: a frame with `method` is never a response.
    m.push_response_frames(sse_response(vec![
        "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/request_permission\",\"params\":{}}\n\n",
        "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"who\":\"mine\"}}\n\n",
    ]));
    m.push_response(http::Response::builder().status(202).body("").unwrap());
    let t = transport_with(m);
    let mut sub = t.notifications();
    // join!: the request must run while we read the fan-out (a bare
    // future is inert until polled — current-thread runtime).
    let pending = t.request("session/prompt", serde_json::json!({"sessionId": "s"}));
    let (got, r) = tokio::join!(sub.recv(), pending);
    let got = got.expect("agent request reaches fan-out");
    assert_eq!(got["method"], "session/request_permission");
    let r = r.expect("pending resolves");
    assert_eq!(r["who"], "mine", "own response resolves the pending");
}
