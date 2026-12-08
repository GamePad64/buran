//! Integration tests: tool calls through the in-process rmcp duplex scaffold
//! in `common/mod.rs`.

mod common;

use common::{call, client_with_server, structured, wait_stopped};

#[tokio::test]
async fn run_command_echo() {
    let (client, server) = client_with_server().await;
    let result = call(
        &client,
        "run_command",
        serde_json::json!({ "command": "echo hi" }),
    )
    .await;
    assert!(!result.is_error.unwrap_or(false), "tool error: {result:?}");
    let v = structured(&result);
    assert_eq!(v["exit_code"], 0);
    assert!(v["stdout"].as_str().unwrap().contains("hi"));
    assert_eq!(v["running"], false);
    server.abort();
}

#[tokio::test]
async fn run_command_timeout_keeps_alive() {
    let (client, server) = client_with_server().await;
    let v = structured(
        &call(
            &client,
            "run_command",
            serde_json::json!({ "command": "sleep 5", "timeout_ms": 200 }),
        )
        .await,
    );
    assert_eq!(v["running"], true);
    assert!(v["exit_code"].is_null());
    let pid = v["pid"].as_u64().expect("pid");

    let status = call(&client, "check_status", serde_json::json!({ "pid": pid })).await;
    assert_eq!(structured(&status)["running"], true);

    let kill = structured(&call(&client, "kill", serde_json::json!({ "pid": pid })).await);
    assert_eq!(kill["killed"], true);
    server.abort();
}

#[tokio::test]
async fn stdin_cat() {
    let (client, server) = client_with_server().await;
    let v = structured(
        &call(
            &client,
            "run_command",
            serde_json::json!({ "command": "cat", "timeout_ms": 300 }),
        )
        .await,
    );
    let pid = v["pid"].as_u64().expect("pid");
    let write = structured(
        &call(
            &client,
            "write_stdin",
            serde_json::json!({ "pid": pid, "data": "line\n", "close_stdin": true }),
        )
        .await,
    );
    assert_eq!(write["ok"], true);

    let final_v = wait_stopped(&client, pid).await;
    // The accumulated snapshot (across check_status polls after
    // write_stdin) must carry the echoed line — no fallback to the initial
    // run_command result, which was taken before any stdin was written.
    let stdout = final_v["stdout"].as_str().unwrap_or_default();
    assert!(stdout.contains("line"), "cat output missing: {final_v}");
    server.abort();
}

#[tokio::test]
async fn run_command_truncates_output() {
    // 400 KB through `yes | head -c 400000` against a 1000-byte per-call
    // cap and a 1024-byte global buffer cap: the returned payload must be
    // cut and `truncated` must be true.
    let (client, server) = client_with_server().await;
    let v = structured(
        &call(
            &client,
            "run_command",
            serde_json::json!({
                "command": "yes | head -c 400000",
                "timeout_ms": 5000,
                "max_output_bytes": 1000
            }),
        )
        .await,
    );
    assert!(!v["running"].as_bool().unwrap_or(true));
    assert_eq!(v["truncated"], true, "expected truncated: {v}");
    assert!(
        v["stdout"].as_str().unwrap().len() <= 1000,
        "stdout exceeds per-call cap: {}",
        v["stdout"].as_str().unwrap().len()
    );
    server.abort();
}

#[tokio::test]
async fn unknown_pid_error() {
    let (client, server) = client_with_server().await;
    // The tool maps an unknown pid to invalid_params, which rmcp delivers to
    // the client as a JSON-RPC error result (ServiceError::McpError).
    let result = client
        .call_tool(rmcp::model::CallToolRequestParam {
            name: "check_status".into(),
            arguments: Some(
                serde_json::json!({ "pid": 12345 })
                    .as_object()
                    .cloned()
                    .expect("object"),
            ),
        })
        .await;
    let err = result.expect_err("unknown pid must error");
    let msg = err.to_string();
    assert!(msg.contains("unknown pid 12345"), "error: {msg}");
    server.abort();
}
