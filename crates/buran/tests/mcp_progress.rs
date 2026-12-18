//! MCP manager progress tests: a scripted stdio server that pushes
//! `notifications/progress` during `tools/call`; the manager must deliver
//! the deltas to a caller-supplied callback.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use buran::mcp::McpManager;
use buran_core::config::McpServerConfig;

fn server(name: &str, command: &str, args: &[&str]) -> McpServerConfig {
    McpServerConfig {
        name: name.to_string(),
        command: command.to_string(),
        args: args.iter().map(|s| s.to_string()).collect(),
        env: BTreeMap::new(),
        source: std::path::PathBuf::from("test"),
    }
}

/// A server that answers the handshake, lists one `echo` tool, and on
/// `tools/call` streams two progress notifications (with the requested
/// progressToken from `_meta`) before the final result.
fn progress_server_script() -> String {
    r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  token=$(printf '%s' "$line" | grep -o '"progressToken":[^,}]*' | sed 's/.*progressToken"://; s/"//g')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2026-07-28","capabilities":{},"serverInfo":{"name":"progress","version":"0"}}}\n' "$id"
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"echo","inputSchema":{"type":"object","properties":{}}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      sleep 0.2
      printf '{"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":%s,"progress":1,"message":"delta one"}}\n' "$token"
      sleep 0.2
      printf '{"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":%s,"progress":2,"message":"delta two"}}\n' "$token"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"done"}]}}\n' "$id"
      ;;
  esac
done
"#
    .to_string()
}

#[tokio::test]
async fn call_surfaces_progress_messages_to_callback() {
    let manager = McpManager::start(
        &[server("prog", "bash", &["-c", &progress_server_script()])],
        Duration::from_secs(10),
    )
    .await
    .expect("manager constructs");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let output = manager
        .call_with_progress("prog/echo", serde_json::json!({}), move |message| {
            let sink = sink.clone();
            Box::pin(async move {
                sink.lock().await.push(message);
            })
        })
        .await
        .expect("call must succeed");
    assert_eq!(output.text, "done");

    let messages = seen.lock().await;
    assert!(
        messages.contains(&"delta one".to_string()) && messages.contains(&"delta two".to_string()),
        "both progress messages must reach the callback: {messages:?}"
    );
    manager.shutdown().await;
}
