#![cfg(feature = "connectome")]

//! Pinned test surface for the webui server shell (Task 10).
//!
//! All tests drive `buran_webui::router(test_state())` with
//! `tower::ServiceExt::oneshot` — no real TCP in unit tests.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use buran_webui::http::{AppState, InEnvelope, OutEnvelope};
use tokio::sync::{broadcast, mpsc};

use tower::ServiceExt;

/// Recorded-envelope fake hub link; also pushes envelopes back onto the
/// state's broadcast channel to simulate hub→browser events.
struct MockHub {
    tx: mpsc::UnboundedSender<InEnvelope>,
    #[allow(dead_code)]
    events: broadcast::Sender<OutEnvelope>,
}

impl buran_webui::http::HubLink for MockHub {
    fn forward(
        &self,
        envelope: InEnvelope,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>> {
        self.tx.send(envelope).expect("mock hub receiver alive");
        Box::pin(std::future::ready(Ok(())))
    }
}

async fn test_state() -> AppState {
    let (tx, _rx) = mpsc::unbounded_channel();
    let (events, _) = broadcast::channel(64);
    AppState::new(Arc::new(MockHub { tx, events }))
}

fn state_with_hub(hub: Arc<dyn buran_webui::http::HubLink>) -> AppState {
    AppState::new(hub)
}

/// Session cwd points at a real temp dir populated like the brief's
/// `/tmp/proj` scenario (fs restriction needs a live cwd to canonicalize).
async fn test_state_with_session_cwd(file: &str, content: &str) -> (AppState, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(proj.join("src/lib.rs"), content).unwrap();
    // Keep the tempdir alive for the process duration by leaking; tests
    // are short-lived.
    let _tmp: &'static tempfile::TempDir = Box::leak(Box::new(tmp));
    let proj = proj.canonicalize().unwrap();
    let st = test_state().await;
    st.add_session(buran_webui::SessionInfo {
        session_id: "s1".to_string(),
        cwd: proj.display().to_string(),
    })
    .await;
    let _ = file;
    (st, proj)
}

async fn get_fs(st: &AppState, session: &str, path: &str) -> axum::response::Response {
    let uri = format!("/api/fs?session={session}&path={}", urlencode(path));
    let app = buran_webui::router(st.clone());
    app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'-' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[tokio::test]
async fn serves_embedded_index() {
    let app = buran_webui::router(test_state().await);
    let res = axum::body::to_bytes(
        app.oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap()
            .into_body(),
        1 << 20,
    )
    .await
    .unwrap();
    assert!(
        std::str::from_utf8(&res)
            .unwrap()
            .contains("<div id=\"app\">")
    );
}

#[tokio::test]
async fn fs_endpoints_refuse_outside_cwd() {
    let (st, _proj) = test_state_with_session_cwd("unused", "pub fn f() {}").await;
    for path in ["/etc/passwd", "../escape"] {
        let res = get_fs(&st, "s1", path).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "path {path}");
    }
    // `proj/../escape` relative to cwd `proj` lexically stays *inside*
    // cwd (proj/proj/../escape → proj/escape): not an escape, so a
    // non-existent file is 404, not 403.
    let res = get_fs(&st, "s1", "proj/../escape").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND, "path proj/../escape");
    let ok = get_fs(&st, "s1", "src/lib.rs").await;
    assert_eq!(ok.status(), StatusCode::OK);
    let body = axum::body::to_bytes(ok.into_body(), 1 << 20).await.unwrap();
    assert_eq!(&body[..], b"pub fn f() {}");
}

#[tokio::test]
async fn fs_put_writes_within_cwd() {
    let (st, proj) = test_state_with_session_cwd("unused", "").await;
    let app = buran_webui::router(st.clone());
    let res = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/fs?session=s1&path={}",
                    urlencode("src/new.txt")
                ))
                .body(Body::from("hello"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    let written = std::fs::read_to_string(proj.join("src/new.txt")).unwrap();
    assert_eq!(written, "hello");
}

#[tokio::test]
async fn fs_unknown_session_is_404() {
    let (st, _proj) = test_state_with_session_cwd("unused", "").await;
    let res = get_fs(&st, "nope", "src/lib.rs").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn sessions_rest_lists_registered_sessions() {
    let st = test_state().await;
    st.add_session(buran_webui::SessionInfo {
        session_id: "s1".into(),
        cwd: "/tmp/proj".into(),
    })
    .await;
    let app = buran_webui::router(st);
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    assert!(std::str::from_utf8(&body).unwrap().contains("\"s1\""));
}

#[tokio::test]
async fn ws_envelope_roundtrip() {
    // WS-over-oneshot is fiddly; per the brief's allowance, exercise the
    // envelope codec + hub forwarding through the WS handler's contract:
    // inbound envelopes reach the hub link, and hub events serialize into
    // the outbound envelopes with the pinned shapes.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (events, mut events_rx) = broadcast::channel(64);
    let st = state_with_hub(Arc::new(MockHub {
        tx,
        events: events.clone(),
    }));

    // A forwarded prompt envelope maps to a hub-shaped request.
    st.hub
        .forward(InEnvelope::Prompt {
            session_id: "s1".into(),
            blocks: vec![serde_json::json!({"type": "text", "text": "hi"})],
        })
        .await
        .unwrap();
    let sent = rx.recv().await.unwrap();
    assert_eq!(
        serde_json::to_value(&sent).unwrap(),
        serde_json::json!({
            "type": "prompt",
            "session_id": "s1",
            "blocks": [{"type": "text", "text": "hi"}]
        })
    );

    // A hub event broadcasts as a session_update envelope.
    let _ = events.send(OutEnvelope::SessionUpdate {
        session_id: "s1".into(),
        payload: serde_json::json!({"sessionUpdate": "agent_message_chunk"}),
    });
    let env = events_rx.recv().await.unwrap();
    let v = serde_json::to_value(&env).unwrap();
    assert_eq!(v["type"], "session_update");
    assert_eq!(v["session_id"], "s1");
    assert_eq!(v["sessionUpdate"], "agent_message_chunk");
}

// --- Subscription gating (the pure WS delivery filter) ---

fn set(ids: &[&str]) -> std::collections::HashSet<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

fn update_for(sid: &str) -> OutEnvelope {
    OutEnvelope::SessionUpdate {
        session_id: sid.to_string(),
        payload: serde_json::json!({}),
    }
}

#[test]
fn filter_subscribed_browser_receives_session_update() {
    use buran_webui::http::delivers_to;
    assert!(delivers_to(&update_for("s1"), &set(&["s1", "s2"])));
}

#[test]
fn filter_unsubscribed_browser_does_not_receive_session_update() {
    use buran_webui::http::delivers_to;
    assert!(!delivers_to(&update_for("s9"), &set(&["s1", "s2"])));
    // Empty subscription set (browser attached to nothing) receives none.
    assert!(!delivers_to(&update_for("s1"), &set(&[])));
}

#[test]
fn filter_detach_stops_delivery() {
    use buran_webui::http::delivers_to;
    let before = set(&["s1"]);
    assert!(delivers_to(&update_for("s1"), &before));
    // After detach the subscription set no longer holds s1.
    let after = set(&[]);
    assert!(!delivers_to(&update_for("s1"), &after));
}

#[test]
fn filter_global_sessions_envelope_reaches_everyone() {
    use buran_webui::http::delivers_to;
    let global = OutEnvelope::Sessions { sessions: vec![] };
    assert!(delivers_to(&global, &set(&[])));
    assert!(delivers_to(&global, &set(&["s1"])));
}

// --- Sessions learned from hub responses (registry) ---

#[tokio::test]
async fn registry_learned_session_becomes_fs_able_and_listable() {
    let st = test_state().await;
    // Simulate RealHubLink pushing a session/new response into the shared
    // registry (as the production binary does).
    st.hub_registry.lock().await.push(buran_webui::SessionInfo {
        session_id: "ws-created".into(),
        cwd: "/tmp/proj".into(),
    });
    // The pump drains within ~50 ms; poll to avoid timing flake.
    for _ in 0..50 {
        if !st.sessions.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let app = buran_webui::router(st.clone());
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    assert!(std::str::from_utf8(&body).unwrap().contains("ws-created"));
}

// --- Web token gating on /api/* (Task 11) ---

async fn get_with_token(
    st: &AppState,
    uri: &str,
    bearer: Option<&str>,
) -> axum::response::Response {
    let app = buran_webui::router(st.clone());
    let mut req = Request::builder().uri(uri);
    if let Some(b) = bearer {
        req = req.header("Authorization", format!("Bearer {b}"));
    }
    app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
}

#[tokio::test]
async fn token_configured_rejects_missing_token() {
    let mut st = test_state().await;
    st.web_token = Some("sekrit".into());
    let res = get_with_token(&st, "/api/sessions", None).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn token_configured_rejects_wrong_token() {
    let mut st = test_state().await;
    st.web_token = Some("sekrit".into());
    let res = get_with_token(&st, "/api/sessions", Some("nope")).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn token_configured_accepts_bearer_and_query() {
    let mut st = test_state().await;
    st.web_token = Some("sekrit".into());
    let via_header = get_with_token(&st, "/api/sessions", Some("sekrit")).await;
    assert_eq!(via_header.status(), StatusCode::OK);
    let via_query = get_with_token(&st, "/api/sessions?token=sekrit", None).await;
    assert_eq!(via_query.status(), StatusCode::OK);
}

#[tokio::test]
async fn token_accepts_lowercase_bearer_scheme() {
    // RFC 9110 §11.2: the auth-scheme is case-insensitive.
    let mut st = test_state().await;
    st.web_token = Some("sekrit".into());
    let app = buran_webui::router(st.clone());
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions")
                .header("Authorization", "bearer sekrit")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    // Mixed case too.
    let app = buran_webui::router(st);
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions")
                .header("Authorization", "BEARER sekrit")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn token_query_value_is_percent_decoded() {
    let mut st = test_state().await;
    // A token with characters that must be escaped in a query string.
    st.web_token = Some("s k/rit%2".into());
    let app = buran_webui::router(st);
    let res = app
        .oneshot(
            Request::builder()
                // %20→space, %2F→slash, trailing %25→% (invalid-pair pass-through check).
                .uri("/api/sessions?token=s%20k%2Frit%252")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn token_configured_statics_stay_open_but_ws_gated() {
    let mut st = test_state().await;
    st.web_token = Some("sekrit".into());
    // The SPA shell carries no data; it stays reachable so the browser can
    // load the app and fail loudly on the gated /api calls.
    let app = buran_webui::router(st.clone());
    let res = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    // WS upgrade without a token is rejected before any upgrade happens.
    let app = buran_webui::router(st);
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/ws")
                .header("connection", "upgrade")
                .header("upgrade", "websocket")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

// --- /api/qr (Task 5: Connect dialog's QR payload) ---

#[tokio::test]
async fn qr_endpoint_serves_svg_when_link_configured() {
    let mut st = test_state().await;
    st.connectome_link = Some(
        "buran://hub?i=abababababababababababababababababababababababababababababababababab&v=1"
            .into(),
    );
    let app = buran_webui::router(st);
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/qr")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()["content-type"],
        "image/svg+xml",
        "the dialog embeds the SVG directly"
    );
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.starts_with("<svg"), "{text}");
    assert!(text.contains("<path"), "module path present");
}

#[tokio::test]
async fn qr_endpoint_is_token_gated() {
    let mut st = test_state().await;
    st.web_token = Some("sekrit".into());
    let app = buran_webui::router(st);
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/qr")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn qr_endpoint_404s_without_connectome() {
    // No connectome_link set: the endpoint must NOT invent a link.
    let st = test_state().await;
    let app = buran_webui::router(st);
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/qr")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn no_token_allows_all_api_requests() {
    let st = test_state().await;
    let res = get_with_token(&st, "/api/sessions", None).await;
    assert_eq!(res.status(), StatusCode::OK);
}

// --- Hub-to-browser pump (final-fix B2) ---

/// A hub notification envelope, as the hub's per-connection forwarder
/// writes it onto the socket.
fn hub_note(method: &str, params: serde_json::Value) -> buran_hub_client::transport::HubUpdate {
    buran_hub_client::transport::HubUpdate {
        session_id: params["sessionId"].as_str().unwrap_or_default().to_string(),
        payload: serde_json::json!({ "jsonrpc": "2.0", "method": method, "params": params }),
    }
}

#[tokio::test]
async fn pump_translates_hub_frames_into_browser_envelopes() {
    let (hub_tx, hub_rx) = broadcast::channel(16);
    let (events, mut events_rx) = broadcast::channel(16);
    buran_webui::pump_hub_updates(hub_rx, events);

    // session/update -> SessionUpdate with the inner update flattened.
    hub_tx
        .send(hub_note(
            "session/update",
            serde_json::json!({
                "sessionId": "s1",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text"}}
            }),
        ))
        .unwrap();
    // _buran/permissionRequest -> PermissionRequest (snake_case id lift).
    hub_tx
        .send(hub_note(
            "_buran/permissionRequest",
            serde_json::json!({
                "sessionId": "s1", "request_id": 7,
                "session_id": "s1",
                "request": {"title": "run tool"}
            }),
        ))
        .unwrap();
    // _buran/permissionResolved -> PermissionResolved.
    hub_tx
        .send(hub_note(
            "_buran/permissionResolved",
            serde_json::json!({"sessionId": "s1", "request_id": 7, "choice": {"optionId": "allow"}}),
        ))
        .unwrap();
    // _buran/sessionUpdated has no browser shape: skipped.
    hub_tx
        .send(hub_note(
            "_buran/sessionUpdated",
            serde_json::json!({"sessionId": "s1", "restored": true}),
        ))
        .unwrap();

    let mut got = Vec::new();
    for _ in 0..3 {
        got.push(
            tokio::time::timeout(std::time::Duration::from_secs(2), events_rx.recv())
                .await
                .expect("pump stalled")
                .expect("channel closed"),
        );
    }
    match &got[0] {
        OutEnvelope::SessionUpdate {
            session_id,
            payload,
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(
                payload,
                &serde_json::json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text"}})
            );
        }
        other => panic!("expected SessionUpdate, got {other:?}"),
    }
    match &got[1] {
        OutEnvelope::PermissionRequest {
            session_id,
            request_id,
            ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(*request_id, 7);
        }
        other => panic!("expected PermissionRequest, got {other:?}"),
    }
    match &got[2] {
        OutEnvelope::PermissionResolved {
            request_id,
            payload,
            ..
        } => {
            assert_eq!(*request_id, 7);
            assert_eq!(payload["optionId"], "allow");
        }
        other => panic!("expected PermissionResolved, got {other:?}"),
    }

    // Nothing else arrived (sessionUpdated skipped): the 4th recv times out.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), events_rx.recv())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn translate_handles_flat_and_missing_session_ids() {
    use buran_webui::translate_hub_update;
    // Pure seam: camelCase sessionId, hub request_id snake_case.
    let env = translate_hub_update(&hub_note(
        "_buran/permissionRequest",
        serde_json::json!({"sessionId": "s9", "request_id": 3, "request": {}}),
    ))
    .expect("translated");
    match env {
        OutEnvelope::PermissionRequest {
            session_id,
            request_id,
            ..
        } => {
            assert_eq!(session_id, "s9");
            assert_eq!(request_id, 3);
        }
        other => panic!("{other:?}"),
    }
    // Unknown methods -> None (no envelope shape).
    assert!(
        translate_hub_update(&hub_note(
            "some/futureMethod",
            serde_json::json!({"sessionId": "s9"})
        ))
        .is_none()
    );
}
