//! `buran-hub attach`: stdio ↔ unix-socket bridge. Any stdio ACP client
//! (Zed) attaches to the hub without knowing the hub framing dialect:
//! JSON-RPC lines in on stdin, length-delimited frames to the hub, and
//! back. `initialize` is intercepted so the client's declared capabilities
//! reach the hub's delegator (Zed's fs becomes the hub's delegate);
//! everything else proxies verbatim. Client EOF detaches the subscriber
//! (the hub's `serve_connection` notices the closed socket) and the
//! bridge exits 0.
//!
//! Logging goes to stderr only — stdout is the client's JSON-RPC channel.

use std::path::PathBuf;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use buran_hub_client::transport::RawSocket;

/// Run the bridge until the client's stdin EOF (or hub closure), then
/// exit cleanly. Explicit `--socket` wins; default resolves via the
/// Task 3 locator (explicit > env > state record > private spawn).
pub async fn run(socket: Option<PathBuf>) -> anyhow::Result<()> {
    let (socket_path, _provenance) = match socket {
        Some(path) => (path, buran_hub_client::locator::HubProvenance::ExternalHub),
        None => buran_hub_client::locator::resolve_socket(None).await?,
    };
    let hub = RawSocket::connect_unix(&socket_path).await?;

    // Split the socket into owned halves: the stdin pump owns the writer,
    // the stdout pump owns the reader. Whichever direction ends first
    // (stdin EOF = client detach, or hub closure) finishes the bridge.
    let (reader, mut writer) = hub.into_parts();
    let stdin_pump = tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            // The bridge's only interception point: `initialize` passes
            // through verbatim — the hub's dispatch reads
            // `clientCapabilities` from the same params and registers the
            // subscriber with its delegator server-side. This hook is
            // where any future rewrite would live.
            if serde_json::from_str::<serde_json::Value>(trimmed)
                .ok()
                .and_then(|v| v.get("method").and_then(|m| m.as_str()).map(String::from))
                .as_deref()
                == Some("initialize")
            {
                tracing::debug!("initialize forwarded: capabilities reach the hub delegator");
            }
            use buran_hub_client::framing;
            if framing::write_frame(&mut writer, trimmed.as_bytes())
                .await
                .is_err()
            {
                break;
            }
        }
        // stdin EOF: client detached. Closing the writer signals the hub
        // connection loop; `close` on the halves drops the socket.
    });
    let stdout_pump = tokio::spawn(async move {
        let mut reader = reader;
        let mut stdout = tokio::io::stdout();
        loop {
            let frame = match buran_hub_client::framing::read_frame(&mut reader).await {
                Ok(f) => f,
                Err(_) => break,
            };
            let message: serde_json::Value = match serde_json::from_slice(&frame) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %e, "unparseable frame from hub");
                    continue;
                }
            };
            let mut line = message.to_string();
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if stdout.flush().await.is_err() {
                break;
            }
        }
    });

    // stdin EOF ends the request direction. Before detaching, drain the
    // hub→stdout pump briefly: the last in-flight response(s) must still
    // reach the client (dropping stdout right at EOF would lose the final
    // reply a lock-step client is waiting on). Then exit 0.
    let _ = stdin_pump.await;
    let drained = tokio::time::timeout(std::time::Duration::from_secs(2), stdout_pump).await;
    if drained.is_err() {
        tracing::debug!("detach drain window elapsed; exiting");
    }
    Ok(())
}
