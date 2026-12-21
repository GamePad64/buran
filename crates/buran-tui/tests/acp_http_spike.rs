//! Spike (ADR 0016 gate) — throwaway probe; if Task 1 passes, this file
//! graduates into transport tests in Task 2.
//!
//! Observed wire format (agent-client-protocol-http 5.3.0, server side):
//!
//! - `GET /health` — plain 200 (axum default route in `server.rs`).
//! - **Initialize handshake is POST-carried**: the first `POST /acp`
//!   whose body is the `initialize` JSON-RPC request *creates* the
//!   connection. Its JSON-RPC response is the POST response body
//!   (`application/json`), and the response carries the connection
//!   identity in headers:
//!   - `Acp-Connection-Id: <id>` — required on every later request.
//! - **Every other POST is fire-and-route**: the response is
//!   `202 ACCEPTED` with (typically) no body. The JSON-RPC response is
//!   routed to a stream instead:
//!   - requests whose params carry `sessionId` (or whose method needs
//!     the `Acp-Session-Id` header) are routed to that session's stream;
//!   - everything else goes to the connection stream.
//! - **`GET /acp`** (headers `Accept: text/event-stream`,
//!   `Acp-Connection-Id`, optional `Acp-Session-Id`) returns an SSE
//!   stream of `data:` events, each a JSON-RPC message (responses,
//!   requests, notifications). **One active subscriber per stream**;
//!   the connection stream answers 409 while busy. No WebSocket needed
//!   for the HTTP transport.
//! - `DELETE /acp` (with `Acp-Connection-Id`) shuts the connection down.
//!
//! VERDICT (2026-12-14): the wire format IS replicable on hclient. The
//! full round trip (health → initialize → session/new → prompt →
//! response) passed in 0.16 s. hclient expressed everything needed:
//! plain POST with headers, `SseStream::new` over the GET response
//! (SseEvent::Message carries the JSON frame string). Two non-obvious
//! facts Task 2 must encode:
//!
//! 1. **Routing**: responses to requests whose params carry `sessionId`
//!    arrive on the SESSION stream (`Acp-Session-Id` GET), everything
//!    else on the connection stream. Task 2 must subscribe the session
//!    stream right after `session/new` and demux by stream, with
//!    id-based correlation within each.
//! 2. **Only initialize answers inline**; every other POST returns 202.
//!
//! `ClientCore` seam for Task 2: `initialize()` inline; then one
//! connection-stream reader task + one session-stream reader per
//! session, each feeding an id→oneshot map and a notification fan-out.
//!
//! Task 1 notes for posterity: request/response correlation
//! CANNOT use POST bodies. The client
//! must open the connection SSE stream *before* the first
//! post-initialize request, assign incrementing JSON-RPC ids, and match
//! responses by `id` off the SSE stream.
//!
//! Run: `cargo test -p buran-tui --test acp_http_spike -- --ignored --nocapture`

use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct KillOnDrop(Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind :0")
        .local_addr()
        .expect("local_addr")
        .port()
}

async fn wait_health(port: u16) {
    let client = hclient::Client::new().expect("hclient client");
    for _ in 0..150 {
        if let Ok(resp) = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await
            && resp.status().is_success()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("hub never became healthy");
}

/// CARGO_BIN_EXE_buran-agent is set only for the binary's own crate, so tests
/// here resolve the workspace build: the workspace target dir is three
/// levels up from the package manifest.
fn hub_binary() -> String {
    std::env::var("CARGO_BIN_EXE_buran-agent").unwrap_or_else(|_| {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("workspace root")
            .join("target/debug/buran-agent")
            .to_str()
            .expect("utf8 path")
            .to_string()
    })
}

#[tokio::test]
#[ignore = "spike: needs a built buran binary; run with `cargo test -p buran-tui --test acp_http_spike -- --ignored`"]
async fn full_acp_round_trip_over_hclient() {
    let port = free_port();
    // CARGO_BIN_EXE_buran-agent is set only for the binary's own crate, so fall
    // back through the workspace target dirs: this worktree's first, the
    // main checkout's second (cargo test may build either).
    let hub_bin = hub_binary();
    // Isolated HOME: the hub reads ~/.config/buran/config.toml, and the
    // developer's real config is a moving target (provider scheme
    // changed under this test once). A minimal `[provider]` in a temp
    // HOME makes the spike hermetic.
    let home = tempfile::tempdir().expect("temp home");
    let cfg_dir = home.path().join(".config/buran");
    std::fs::create_dir_all(&cfg_dir).expect("cfg dir");
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[providers.main]\nbase_url = \"http://127.0.0.1:9\"\napi_key = \"k\"\n\n[roles]\nsession = \"main/test-model\"\n",
    )
    .expect("write config");
    let hub = Command::new(&hub_bin)
        .args(["serve", "--listen", &format!("127.0.0.1:{port}")])
        .env("HOME", home.path())
        .stdout(Stdio::null())
        // Hub logs go to stderr; keep them for the failure path.
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .expect("spawn hub");
    let mut hub_guard = KillOnDrop(hub);
    let _ = &mut hub_guard.0;

    wait_health(port).await;

    let client = hclient::Client::new().expect("hclient client");
    let base = format!("http://127.0.0.1:{port}");

    // 1. initialize via POST /acp — creates the connection; response body
    //    is the JSON-RPC result, connection id in headers.
    let init = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": { "fs": { "readTextFile": true, "writeTextFile": true } }
        }
    });
    let resp = client
        .post(format!("{base}/acp"))
        .header("Content-Type", "application/json")
        .body(init.to_string())
        .send()
        .await
        .expect("initialize POST");
    assert!(
        resp.status().is_success(),
        "initialize status {}",
        resp.status()
    );
    let conn_id = resp
        .headers()
        .get("acp-connection-id")
        .expect("connection id header")
        .to_str()
        .expect("ascii")
        .to_string();
    let init_body: serde_json::Value =
        serde_json::from_str(&resp.collect().await.expect("body").text().expect("utf8"))
            .expect("json");
    assert!(
        init_body.get("result").is_some(),
        "initialize result: {init_body}"
    );

    // 2. Open the connection SSE stream BEFORE further requests: the
    //    responses to session/new and session/prompt arrive here.
    let sse_resp = client
        .get(format!("{base}/acp"))
        .header("Accept", "text/event-stream")
        .header("Acp-Connection-Id", &conn_id)
        .send()
        .await
        .expect("SSE GET");
    assert!(
        sse_resp.status().is_success(),
        "sse status {}",
        sse_resp.status()
    );
    let mut sse = hclient::sse::SseStream::new(sse_resp, hclient::sse::DEFAULT_MAX_EVENT_SIZE)
        .expect("sse stream");

    // 3. session/new (fires POST 202; response arrives over SSE).
    client
        .post(format!("{base}/acp"))
        .header("Content-Type", "application/json")
        .header("Acp-Connection-Id", &conn_id)
        .body(
            serde_json::json!({
                "jsonrpc": "2.0", "id": 2, "method": "session/new",
                "params": { "cwd": std::env::temp_dir().to_string_lossy(), "mcpServers": [] }
            })
            .to_string(),
        )
        .send()
        .await
        .expect("session/new POST");

    // 4. Read SSE frames until the session/new response (id 2), then send
    //    session/prompt and await its response — proving notifications and
    //    responses both flow over one SSE stream.
    let mut session_id = None;
    let mut got_prompt_response = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut sent_prompt = false;
    while tokio::time::Instant::now() < deadline {
        let Some(event) = tokio::time::timeout_at(deadline, sse.next())
            .await
            .ok()
            .flatten()
        else {
            break;
        };
        let event = event.expect("sse event");
        let data = match event {
            hclient::sse::SseEvent::Message { data, .. } => data,
            hclient::sse::SseEvent::Comment(_) => continue,
            hclient::sse::SseEvent::Retry(_) => continue,
        };
        let msg: serde_json::Value = serde_json::from_str(&data).expect("json frame");
        if msg.get("id") == Some(&serde_json::json!(2)) {
            let result = &msg["result"];
            session_id = result
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(String::from);
            let sid = session_id.clone().expect("session id");
            // Routing rule confirmed from http_server.rs: a message whose
            // params carry sessionId routes responses to that SESSION's
            // SSE stream, not the connection stream. session/prompt
            // therefore answers on a session-scoped subscription.
            let sse_resp = client
                .get(format!("{base}/acp"))
                .header("Accept", "text/event-stream")
                .header("Acp-Connection-Id", &conn_id)
                .header("Acp-Session-Id", &sid)
                .send()
                .await
                .expect("session SSE GET");
            assert!(
                sse_resp.status().is_success(),
                "session sse status {}",
                sse_resp.status()
            );
            sse = hclient::sse::SseStream::new(sse_resp, hclient::sse::DEFAULT_MAX_EVENT_SIZE)
                .expect("session sse stream");
            // 5. prompt — proves the session is update-capable.
            client
                .post(format!("{base}/acp"))
                .header("Content-Type", "application/json")
                .header("Acp-Connection-Id", &conn_id)
                .header("Acp-Session-Id", session_id.as_deref().expect("session id"))
                .body(
                    serde_json::json!({
                        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
                        "params": {
                            "sessionId": session_id,
                            "prompt": [{ "type": "text", "text": "Reply with the single word: ok" }]
                        }
                    })
                    .to_string(),
                )
                .send()
                .await
                .expect("prompt POST");
            sent_prompt = true;
        }
        if msg.get("id") == Some(&serde_json::json!(3)) {
            assert!(
                msg.get("result").is_some() || msg.get("error").is_some(),
                "prompt response frame: {msg}"
            );
            got_prompt_response = true;
            break;
        }
    }
    assert!(session_id.is_some(), "never got session/new response");
    assert!(sent_prompt, "prompt was never sent");
    assert!(
        got_prompt_response,
        "never got session/prompt response over SSE"
    );
}

#[tokio::test]
#[ignore = "spike: needs a built buran binary"]
async fn health_endpoint_responds() {
    let port = free_port();
    let hub_bin = hub_binary();
    let hub = Command::new(&hub_bin)
        .args(["serve", "--listen", &format!("127.0.0.1:{port}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn hub");
    let mut guard = KillOnDrop(hub);
    wait_health(port).await;
    guard.0.kill().expect("kill");
}
