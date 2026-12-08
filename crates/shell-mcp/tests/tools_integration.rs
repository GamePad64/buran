//! Integration tests: drive the real rmcp service in-process through a
//! `tokio::io::duplex` transport pair — the same seam rmcp's own tests use
//! (see rmcp 0.8.5 `tests/test_message_protocol.rs`). No subprocess needed:
//! rmcp implements `IntoTransport` for `(AsyncRead, AsyncWrite)` pairs
//! (`transport::async_rw`), so `(client_read, server_write)` /
//! `(server_read, client_write)` wiring over one duplex gives a genuine
//! bidirectional JSON-RPC channel.

use rmcp::model::CallToolResult;
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use shell_mcp::limits::Limits;
use shell_mcp::tools::ShellMcp;

fn limits() -> Limits {
    Limits {
        max_timeout_ms: 5_000,
        max_output_bytes: 1_048_576,
        kill_grace_ms: 500,
    }
}

type ClientService = RunningService<RoleClient, ()>;

async fn client_with_server() -> (ClientService, tokio::task::JoinHandle<()>) {
    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        let service = ShellMcp::new(limits())
            .serve(server_stream)
            .await
            .expect("server start");
        let _ = service.waiting().await;
    });
    let client = ().serve(client_stream).await.expect("client start");
    (client, server)
}

fn structured(result: &CallToolResult) -> serde_json::Value {
    result
        .structured_content
        .as_ref()
        .expect("tool returned structured content")
        .clone()
}

async fn call(
    client: &ClientService,
    name: &'static str,
    args: serde_json::Value,
) -> CallToolResult {
    let arguments = match args {
        serde_json::Value::Object(map) => map,
        other => panic!("expected object arguments, got {other}"),
    };
    client
        .call_tool(rmcp::model::CallToolRequestParam {
            name: name.into(),
            arguments: Some(arguments),
        })
        .await
        .expect("call_tool round trip")
}

// Poll check_status until the process stops, accumulating incremental
// stdout/stderr across snapshots (check_status drains the cursor, so any
// single snapshot may be empty even though output was delivered).
async fn wait_stopped(client: &ClientService, pid: u64) -> serde_json::Value {
    let mut stdout = String::new();
    let mut stderr = String::new();
    for _ in 0..200 {
        let status = call(client, "check_status", serde_json::json!({ "pid": pid })).await;
        let v = structured(&status);
        stdout.push_str(v["stdout"].as_str().unwrap_or_default());
        stderr.push_str(v["stderr"].as_str().unwrap_or_default());
        if v.get("running").and_then(|r| r.as_bool()) != Some(true) {
            let mut v = v;
            v["stdout"] = serde_json::Value::String(stdout);
            v["stderr"] = serde_json::Value::String(stderr);
            return v;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("process {pid} never stopped");
}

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
