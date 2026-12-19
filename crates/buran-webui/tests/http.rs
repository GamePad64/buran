#![cfg(feature = "connectome")]

//! Pinned test surface for the webui server shell (Task 10).
//!
//! All tests drive `buran_webui::router(test_state())` with
//! `tower::ServiceExt::oneshot` — no real TCP in unit tests.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use buran_webui::http::{AppState, RpcRequest};
use tokio::sync::{broadcast, mpsc};

use tower::ServiceExt;

/// Recorded-call fake hub link: records every (method, params) the browser
/// sends and answers with a canned result.
struct MockHub {
    tx: mpsc::UnboundedSender<(String, serde_json::Value)>,
    reply: serde_json::Value,
}

impl buran_webui::http::HubLink for MockHub {
    fn call(
        &self,
        method: String,
        params: serde_json::Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<serde_json::Value>> + Send + '_>,
    > {
        self.tx
            .send((method, params))
            .expect("mock hub receiver alive");
        let reply = self.reply.clone();
        Box::pin(std::future::ready(Ok(reply)))
    }
}

async fn test_state() -> AppState {
    let (tx, _rx) = mpsc::unbounded_channel();
    AppState::new(Arc::new(MockHub {
        tx,
        reply: serde_json::json!({}),
    }))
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
}

#[tokio::test]
async fn fs_put_writes_within_cwd() {
    let (st, proj) = test_state_with_session_cwd("unused", "").await;
    let app = buran_webui::router(st.clone());
    let res = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/fs?session=s1&path=src%2Fnew.rs")
                .body(Body::from("fn main() {}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    let written = std::fs::read_to_string(proj.join("src/new.rs")).unwrap();
    assert_eq!(written, "fn main() {}");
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
        session_id: "abc".into(),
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
    assert!(std::str::from_utf8(&body).unwrap().contains("\"abc\""));
}

// --- JSON-RPC dispatch (the pure WS inbound seam) ---

async fn rpc_ok(method: &str, params: serde_json::Value) -> serde_json::Value {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let hub = Arc::new(MockHub {
        tx,
        reply: serde_json::json!({"sessionId": "new-1", "cwd": "/tmp/proj"}),
    });
    let st = state_with_hub(hub);
    let resp = buran_webui::handle_rpc_call(
        &st,
        1,
        RpcRequest {
            id: serde_json::json!(42),
            method: method.to_string(),
            params: params.clone(),
        },
    )
    .await;
    let v = resp.expect("ok response");
    assert_eq!(v["jsonrpc"], "2.0");
    assert_eq!(v["id"], 42);
    assert!(v.get("error").is_none(), "unexpected error: {v}");
    let (sent_method, sent_params) = rx.recv().await.expect("hub called");
    if !params.is_null() {
        assert_eq!(
            serde_json::to_value(&sent_params).unwrap(),
            params.clone(),
            "params passed to the hub verbatim"
        );
    }
    // The method the webui derives from the browser request.
    assert_eq!(sent_method, hub_method_for(method));
    v
}

/// Browser JSON-RPC method → hub method (the pinned mapping).
fn hub_method_for(browser_method: &str) -> &'static str {
    match browser_method {
        "session/new" => "session/new",
        "session/prompt" => "session/prompt",
        "session/cancel" => "session/cancel",
        "session/set_mode" => "session/set_mode",
        "session/set_model" => "session/set_model",
        "permission/reply" => "_buran/permissionReply",
        "session/list" => "_buran/hubListSessions",
        other => panic!("no pinned hub mapping for {other}"),
    }
}

#[tokio::test]
async fn rpc_session_new_forwards_to_hub() {
    let v = rpc_ok("session/new", serde_json::json!({"cwd": "/tmp/proj"})).await;
    assert_eq!(v["result"]["sessionId"], "new-1");
}

#[tokio::test]
async fn rpc_session_prompt_forwards_to_hub() {
    rpc_ok(
        "session/prompt",
        serde_json::json!({"sessionId": "s1", "blocks": [{"type": "text", "text": "hi"}]}),
    )
    .await;
}

#[tokio::test]
async fn rpc_permission_reply_maps_to_buran_method() {
    rpc_ok(
        "permission/reply",
        serde_json::json!({"request_id": 7, "outcome": {"optionId": "allow"}}),
    )
    .await;
}

#[tokio::test]
async fn rpc_session_list_maps_to_hub_listing() {
    rpc_ok("session/list", serde_json::Value::Null).await;
}

#[tokio::test]
async fn rpc_unknown_method_is_method_not_found() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let st = state_with_hub(Arc::new(MockHub {
        tx,
        reply: serde_json::json!({}),
    }));
    let resp = buran_webui::handle_rpc_call(
        &st,
        1,
        RpcRequest {
            id: serde_json::json!(1),
            method: "bogus/method".to_string(),
            params: serde_json::Value::Null,
        },
    )
    .await
    .unwrap();
    assert_eq!(resp["error"]["code"], -32601);
}

#[tokio::test]
async fn rpc_invalid_json_is_parse_error() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let st = state_with_hub(Arc::new(MockHub {
        tx,
        reply: serde_json::json!({}),
    }));
    let resp = buran_webui::handle_rpc_raw(&st, 1, "not json at all")
        .await
        .unwrap();
    assert_eq!(resp["error"]["code"], -32700);
}

#[tokio::test]
async fn rpc_missing_method_is_invalid_request() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let st = state_with_hub(Arc::new(MockHub {
        tx,
        reply: serde_json::json!({}),
    }));
    let resp = buran_webui::handle_rpc_raw(&st, 1, r#"{"jsonrpc":"2.0","id":1}"#)
        .await
        .unwrap();
    assert_eq!(resp["error"]["code"], -32600);
}

#[tokio::test]
async fn rpc_attach_detach_are_local_bookkeeping() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let st = state_with_hub(Arc::new(MockHub {
        tx,
        reply: serde_json::json!({}),
    }));
    let resp = buran_webui::handle_rpc_call(
        &st,
        1,
        RpcRequest {
            id: serde_json::json!(5),
            method: "session/attach".to_string(),
            params: serde_json::json!({"sessionId": "s1"}),
        },
    )
    .await
    .unwrap();
    assert!(resp.get("error").is_none(), "{resp}");
    let subs = st.subscriptions.lock().await;
    assert!(subs.get(&1).is_some_and(|s| s.contains("s1")));
}

// --- Subscription gating (the pure WS delivery filter) ---

fn note(method: &str, params: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params})
}

fn session_of(v: &serde_json::Value) -> Option<&str> {
    v["params"]["sessionId"].as_str()
}

#[test]
fn filter_subscribed_browser_receives_session_update() {
    use buran_webui::http::delivers_to;
    let v = note("session/update", serde_json::json!({"sessionId": "s1"}));
    assert!(delivers_to(
        &v,
        &std::collections::HashSet::from(["s1".to_string(), "s2".to_string(),])
    ));
}

#[test]
fn filter_unsubscribed_browser_does_not_receive_session_update() {
    use buran_webui::http::delivers_to;
    let s1 = note("session/update", serde_json::json!({"sessionId": "s1"}));
    let s9 = note("session/update", serde_json::json!({"sessionId": "s9"}));
    let attached: std::collections::HashSet<String> = ["s1".to_string(), "s2".to_string()].into();
    assert!(!delivers_to(&s9, &attached));
    // Empty subscription set (browser attached to nothing) receives none.
    assert!(!delivers_to(&s1, &std::collections::HashSet::new()));
    // A notification without a session is global.
    let global = note("_buran/sessionUpdated", serde_json::json!({}));
    assert_eq!(session_of(&global), None);
    assert!(delivers_to(&global, &std::collections::HashSet::new()));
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
async fn pump_translates_hub_frames_into_rpc_notifications() {
    let (hub_tx, hub_rx) = broadcast::channel(16);
    let (events, mut events_rx) = broadcast::channel(16);
    buran_webui::pump_hub_updates(hub_rx, events);

    // session/update → JSON-RPC notification with the inner update.
    hub_tx
        .send(hub_note(
            "session/update",
            serde_json::json!({
                "sessionId": "s1",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text"}}
            }),
        ))
        .unwrap();
    // _buran/permissionRequest → permission/request notification.
    hub_tx
        .send(hub_note(
            "_buran/permissionRequest",
            serde_json::json!({
                "sessionId": "s1", "request_id": 7,
                "request": {"title": "run tool"}
            }),
        ))
        .unwrap();
    // _buran/permissionResolved → permission/resolved notification.
    hub_tx
        .send(hub_note(
            "_buran/permissionResolved",
            serde_json::json!({"sessionId": "s1", "request_id": 7, "choice": {"optionId": "allow"}}),
        ))
        .unwrap();
    // _buran/sessionUpdated is passed through verbatim (opaque to the SPA).
    hub_tx
        .send(hub_note(
            "_buran/sessionUpdated",
            serde_json::json!({"sessionId": "s1", "restored": true}),
        ))
        .unwrap();

    let mut got = Vec::new();
    for _ in 0..4 {
        got.push(
            tokio::time::timeout(std::time::Duration::from_secs(2), events_rx.recv())
                .await
                .expect("pump stalled")
                .expect("channel closed"),
        );
    }
    assert_eq!(got[0]["jsonrpc"], "2.0", "JSON-RPC 2.0 envelope");
    assert!(got[0].get("id").is_none(), "notifications have no id");
    assert_eq!(got[0]["method"], "session/update");
    assert_eq!(
        got[0]["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    assert_eq!(got[0]["params"]["sessionId"], "s1");

    assert_eq!(got[1]["method"], "permission/request");
    assert_eq!(got[1]["params"]["sessionId"], "s1");
    assert_eq!(got[1]["params"]["request_id"], 7);
    assert_eq!(got[1]["params"]["request"]["title"], "run tool");

    assert_eq!(got[2]["method"], "permission/resolved");
    assert_eq!(got[2]["params"]["request_id"], 7);
    assert_eq!(got[2]["params"]["choice"]["optionId"], "allow");

    // Unknown methods pass through verbatim as notifications.
    assert_eq!(got[3]["method"], "_buran/sessionUpdated");
    assert_eq!(got[3]["params"]["restored"], true);
}

#[tokio::test]
async fn translate_preserves_request_ids_and_defaults_session() {
    use buran_webui::translate_hub_update;
    // Flat hub request_id (snake_case on the hub wire) stays snake_case;
    // a params without sessionId falls back to the update's session tag.
    let v = translate_hub_update(&hub_note(
        "_buran/permissionRequest",
        serde_json::json!({"request_id": 3, "request": {}}),
    ))
    .expect("translated");
    assert_eq!(v["method"], "permission/request");
    assert_eq!(v["params"]["request_id"], 3);
    // Unknown methods still pass through verbatim.
    let other = translate_hub_update(&hub_note(
        "some/futureMethod",
        serde_json::json!({"sessionId": "s9"}),
    ))
    .expect("passthrough");
    assert_eq!(other["method"], "some/futureMethod");
}
