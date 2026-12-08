//! Shared integration-test scaffold: drive the real rmcp service in-process
//! through a `tokio::io::duplex` transport pair — the same seam rmcp's own
//! tests use (see rmcp 0.8.5 `tests/test_message_protocol.rs`). No subprocess
//! needed: rmcp implements `IntoTransport` for `(AsyncRead, AsyncWrite)` pairs
//! (`transport::async_rw`), so `(client_read, server_write)` /
//! `(server_read, client_write)` wiring over one duplex gives a genuine
//! bidirectional JSON-RPC channel.

#![allow(dead_code)]

use rmcp::model::CallToolResult;
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use shell_mcp::limits::Limits;
use shell_mcp::tools::ShellMcp;

pub fn limits() -> Limits {
    Limits {
        max_timeout_ms: 5_000,
        max_output_bytes: 1_048_576,
        kill_grace_ms: 500,
    }
}

pub type ClientService = RunningService<RoleClient, ()>;

pub async fn client_with_server() -> (ClientService, tokio::task::JoinHandle<()>) {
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

pub fn structured(result: &CallToolResult) -> serde_json::Value {
    result
        .structured_content
        .as_ref()
        .expect("tool returned structured content")
        .clone()
}

pub async fn call(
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

/// Poll check_status until the process stops, accumulating incremental
/// stdout/stderr across snapshots (check_status drains the cursor, so any
/// single snapshot may be empty even though output was delivered).
pub async fn wait_stopped(client: &ClientService, pid: u64) -> serde_json::Value {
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
