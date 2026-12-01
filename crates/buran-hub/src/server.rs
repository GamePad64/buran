//! Hub server: unix-socket accept loop speaking the length-delimited JSON
//! dialect from Task 2 (`buran_hub_client::framing`).
//!
//! TRANSPORT RULING (documented per the Task 4 brief): we do NOT use
//! `agent-client-protocol-http`'s axum server socket here — the v1 hub
//! dialect is length-delimited JSON over a unix socket, and the client
//! side (`buran_hub_client::transport::HubConnection`) already speaks
//! exactly that. Reusing `framing::{read_frame, write_frame}` keeps both
//! ends on one codec, so the axum HTTP stack would add a transport the
//! client never speaks. `agent-client-protocol`'s server-side traits sit
//! on stdio/HTTP line transports and cannot wrap a `UnixStream` framed
//! this way either; hence a hand-rolled dispatch table over the FIXED
//! method list, mirroring `HubRequest::method()` names on the wire.

use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;

use buran_hub_client::framing;

use crate::registry::{RegistryHandle, SessionEntry, SessionState};
use crate::state_file;

/// Server state shared across connection tasks.
#[derive(Clone)]
pub struct HubState {
    pub registry: RegistryHandle,
    /// Session multiplexer: fan-out, busy prompts, first-wins permissions.
    pub mux: Arc<crate::session_mux::SessionMux>,
    /// fs/terminal delegation to capable subscriber clients.
    pub delegator: Arc<crate::capabilities::Delegator>,
    /// Whether spawned agents may serve fs from their bundled MCP fallback
    /// (the buran-core config line) when no delegate exists.
    pub bundled_fs_fallback: bool,
}

impl HubState {
    pub fn new(registry: RegistryHandle) -> Self {
        Self::with_delegator(
            registry,
            Arc::new(crate::capabilities::Delegator::new()),
            true,
        )
    }

    /// Explicit constructor (tests inject a delegator; production wires
    /// the hub's shared one).
    pub fn with_delegator(
        registry: RegistryHandle,
        delegator: Arc<crate::capabilities::Delegator>,
        bundled_fs_fallback: bool,
    ) -> Self {
        Self {
            registry,
            mux: Arc::new(crate::session_mux::SessionMux::unattached()),
            delegator,
            bundled_fs_fallback,
        }
    }
}

/// Run the hub on `socket` until SIGINT/SIGTERM. Writes the `hub.json`
/// state record at start, removes it on graceful shutdown.
pub async fn run(socket: &Path) -> anyhow::Result<()> {
    run_inner(
        socket,
        &state_file::record_path(),
        crate::registry::Registry::new().handle(),
    )
    .await
}

/// `run` with an injected registry and record path (tests avoid touching
/// the real `~/.local/state`).
pub async fn run_with(
    socket: &Path,
    record: &Path,
    registry: RegistryHandle,
) -> anyhow::Result<()> {
    run_inner(socket, record, registry).await
}

async fn run_inner(socket: &Path, record: &Path, registry: RegistryHandle) -> anyhow::Result<()> {
    if let Some(parent) = socket.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    // A stale socket file from a crashed previous hub would make bind fail,
    // but a LIVE hub must not be robbed of its socket: if the path still
    // answers the dialect handshake, refuse to start (SocketConnection
    // performs the full `b'J'` exchange, so a non-hub file fails it too).
    if buran_hub_client::transport::SocketConnection::connect_unix(socket)
        .await
        .is_ok()
    {
        anyhow::bail!("hub already listening at {}", socket.display());
    }
    let _ = tokio::fs::remove_file(socket).await;
    let listener = UnixListener::bind(socket)?;

    state_file::write(socket, Some(record))?;
    tracing::info!(socket = %socket.display(), "hub listening");

    let state = HubState::new(registry);
    let mut shutdown = std::pin::pin!(shutdown_signal());

    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                let (stream, _addr) = match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        tracing::warn!(error = %e, "accept failed");
                        continue;
                    }
                };
                let state = state.clone();
                tokio::spawn(async move {
                    if let Err(e) = serve_connection(stream, state).await {
                        tracing::warn!(error = %e, "connection ended with error");
                    }
                });
            }
        }
    }

    state_file::remove(Some(record))?;
    tracing::info!("hub shut down");
    Ok(())
}

/// SIGINT or SIGTERM, first one wins.
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

/// Global id source for hub→client JSON-RPC requests (fs/terminal
/// delegation). Distinct from per-connection client request ids only for
/// readability; correlation is per connection anyway.
fn next_rpc_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// One client connection: dialect handshake, then JSON-RPC dispatch loop.
/// The same loop serves both directions: client→hub requests (dispatch
/// table) and hub→client requests (delegation responses), keyed by
/// `pending` correlation.
async fn serve_connection(stream: UnixStream, state: HubState) -> anyhow::Result<()> {
    let (mut reader, mut writer) = tokio::io::split(stream);

    // Dialect handshake: the client sends `b'J'`, we answer `b'J'`.
    let mut dialect = [0u8; 1];
    reader.read_exact(&mut dialect).await?;
    if dialect[0] != framing::DIALECT_BYTE {
        anyhow::bail!("unsupported hub dialect byte 0x{:02x}", dialect[0]);
    }
    writer.write_all(&[framing::DIALECT_BYTE]).await?;

    let per_conn = PerConnection {
        next_id: 0,
        client_label: format!("conn-{}", next_client_label()),
        sessions: std::collections::HashMap::new(),
    };
    let conn = Arc::new(Mutex::new(per_conn));

    // Hub→client delegation channel: the responder closure enqueues its
    // request frame and its reply slot; the main loop writes the frame and
    // correlates the response. Keeping the WRITER in the main loop avoids
    // a second writer owner on the socket.
    let (to_client, mut from_responder) = tokio::sync::mpsc::unbounded_channel::<ToClient>();
    let responder: crate::capabilities::Responder = make_responder(to_client.clone());

    // In-flight hub→client delegation requests, correlated by id.
    let pending: PendingMap = Arc::new(StdMutex::new(HashMap::new()));

    loop {
        // Drain whatever the responder queued (fast, non-blocking) before
        // blocking on the socket read. An empty queue (`Empty`) is the
        // normal case — NOT an end-of-connection signal; only a closed
        // channel (`Disconnected`) ends the loop, and that coincides with
        // this task ending anyway.
        while let Ok(ToClient::Request { frame, reply_tx }) = from_responder.try_recv() {
            let request_id = extract_request_id(&frame);
            if let Ok(mut p) = pending.lock() {
                p.insert(request_id, reply_tx);
            }
            // Bounded write: a stuck subscriber fails its own delegation
            // attempt instead of stalling this loop forever.
            let write = framing::write_frame(&mut writer, &frame);
            if tokio::time::timeout(crate::capabilities::DELEGATION_TIMEOUT, write)
                .await
                .is_err()
                && let Some(reply_tx) = take_pending(&pending, request_id)
            {
                let _ = reply_tx.send(Err("write to subscriber timed out".into()));
            }
        }

        let payload = match framing::read_frame(&mut reader).await {
            Ok(p) => p,
            Err(_) => break,
        };
        let message: serde_json::Value = match serde_json::from_slice(&payload) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "unparseable frame from subscriber");
                continue;
            }
        };

        // A response to a hub→client delegation request?
        if message.get("method").is_none() {
            if let Some(request_id) = message.get("id").and_then(|i| i.as_u64()) {
                let result = if let Some(err) = message.get("error") {
                    Err(err.to_string())
                } else {
                    Ok(message
                        .get("result")
                        .map(|r| r.to_string())
                        .unwrap_or_else(|| "null".to_string()))
                };
                if let Some(reply_tx) = take_pending(&pending, request_id) {
                    let _ = reply_tx.send(result);
                }
                continue;
            }
            // A response with no in-flight id: ignore (late reply after a
            // timeout already failed the attempt).
            continue;
        }

        let id = message
            .get("id")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let method = message
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .to_string();
        let params = message
            .get("params")
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        let response = dispatch(&method, &params, &state, &conn, &responder).await;
        let reply = match response {
            Ok(result) => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            }),
            Err(message) => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32000, "message": message},
            }),
        };
        if framing::write_frame(&mut writer, &serde_json::to_vec(&reply)?)
            .await
            .is_err()
        {
            break;
        }
    }

    // Detach: the subscriber leaves every delegation chain.
    let client_label = conn.lock().await.client_label.clone();
    state.delegator.client_gone(&client_label).await;
    Ok(())
}

/// One queued hub→client item: a delegation request frame to write, with
/// the slot its correlated response must land in.
enum ToClient {
    Request {
        frame: Vec<u8>,
        reply_tx: tokio::sync::oneshot::Sender<Result<String, String>>,
    },
}

/// Build the hub→client responder closure for one subscriber connection:
/// enqueue a delegation request frame plus its reply slot; the connection
/// loop writes the frame and correlates the response.
fn make_responder(
    to_client: tokio::sync::mpsc::UnboundedSender<ToClient>,
) -> crate::capabilities::Responder {
    Arc::new(move |method: &str, params: &serde_json::Value| {
        let to_client = to_client.clone();
        let method = method.to_string();
        let params = params.clone();
        Box::pin(async move {
            let request_id = next_rpc_id();
            let envelope = serde_json::json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "method": method,
                "params": params,
            });
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            to_client
                .send(ToClient::Request {
                    frame: serde_json::to_vec(&envelope)
                        .map_err(|e| format!("frame serialize failed: {e}"))?,
                    reply_tx,
                })
                .map_err(|_| "subscriber connection closed".to_string())?;
            // The delegator bounds each attempt with DELEGATION_TIMEOUT;
            // this await is covered by that.
            reply_rx
                .await
                .unwrap_or_else(|_| Err("subscriber connection dropped".to_string()))
        }) as Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
    })
}

/// Pull the numeric id out of an already-serialized request envelope.
fn extract_request_id(frame: &[u8]) -> u64 {
    serde_json::from_slice::<serde_json::Value>(frame)
        .ok()
        .and_then(|v| v.get("id").and_then(|i| i.as_u64()))
        .unwrap_or(0)
}

/// Remove and return one pending reply slot.
fn take_pending(
    pending: &PendingMap,
    request_id: u64,
) -> Option<tokio::sync::oneshot::Sender<Result<String, String>>> {
    pending.lock().ok()?.remove(&request_id)
}

/// Successful dispatch result (already JSON-shaped).
type DispatchResult = Result<serde_json::Value, String>;

/// In-flight hub→client delegation requests, correlated by id.
type PendingMap = Arc<StdMutex<HashMap<u64, tokio::sync::oneshot::Sender<Result<String, String>>>>>;

/// Monotonic per-connection label source (delegator key).
fn next_client_label() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Session bookkeeping local to one client connection: maps the
/// connection's session ids to their registry entries' agent children
/// (agent attachment per session is a Task 7+ item; registry wiring is
/// live now).
struct PerConnection {
    next_id: u64,
    /// This connection's label in the delegator (set at initialize; the
    /// registry's owner tracking decides `is_owner`, not the label).
    client_label: String,
    #[allow(dead_code)] // consumed when per-session agents attach.
    sessions: std::collections::HashMap<String, SessionEntry>,
}

/// The dispatch table over the FIXED method list. `session/prompt` and
/// `session/cancel` forward through the mux; the remaining `session/*`
/// stubs are filled by later tasks.
async fn dispatch(
    method: &str,
    params: &serde_json::Value,
    state: &HubState,
    conn: &Arc<Mutex<PerConnection>>,
    responder: &crate::capabilities::Responder,
) -> DispatchResult {
    match method {
        // ACP initialize: negotiate protocol version AND register the
        // subscriber's client capabilities with the delegator, binding the
        // real hub→client responder (the fs/* request closure over this
        // connection). is_owner=false here: ownership is a session-level
        // fact (the session creator), set on `session/new`.
        "initialize" => {
            let caps = params
                .get("clientCapabilities")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let fs = caps.get("fs");
            let client_caps = crate::capabilities::ClientCaps {
                fs: fs
                    .and_then(|f| f.get("readTextFile").or_else(|| f.get("writeTextFile")))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                terminal: caps
                    .get("terminal")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            };
            let client = conn.lock().await.client_label.clone();
            state
                .delegator
                .register_with_responder(&client, client_caps, false, Arc::clone(responder))
                .await;
            Ok(serde_json::json!({
                "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(serde_json::json!(1)),
                "agentCapabilities": {},
                "authMethods": [],
            }))
        }
        "session/new" => {
            let session_id = mint_session_id(conn).await;
            let cwd = params
                .get("cwd")
                .and_then(|c| c.as_str())
                .unwrap_or_default()
                .to_string();
            let entry = SessionEntry {
                id: session_id.clone(),
                cwd,
                agent_bin: "buran serve".to_string(),
                state: SessionState::Live,
            };
            state.registry.upsert(entry.clone()).await;
            conn.lock().await.sessions.insert(session_id.clone(), entry);
            // The connection that creates a session is its owner: it heads
            // every delegation chain for that session (session-level fact,
            // set once per connection here).
            let client = conn.lock().await.client_label.clone();
            state.delegator.set_owner(&client).await;
            Ok(serde_json::json!({ "sessionId": session_id }))
        }
        "session/load" => {
            let session_id = params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string();
            Ok(serde_json::json!({ "sessionId": session_id }))
        }
        "session/prompt" => {
            let session_id = params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string();
            let blocks = params
                .get("blocks")
                .and_then(|b| b.as_array())
                .cloned()
                .unwrap_or_default();
            match state.mux.prompt(&session_id, blocks).await {
                Ok(result) => Ok(result),
                Err(crate::session_mux::MuxError::Busy) => {
                    Err("session is busy with another turn".to_string())
                }
                Err(error) => Err(error.to_string()),
            }
        }
        "session/cancel" => {
            let session_id = params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string();
            state
                .mux
                .cancel(&session_id)
                .await
                .map(|()| serde_json::Value::Null)
                .map_err(|error| error.to_string())
        }
        "session/set_mode" => Ok(serde_json::Value::Null),
        "session/set_model" => Ok(serde_json::Value::Null),
        "_buran/permissionReply" => {
            let request_id = params
                .get("request_id")
                .and_then(|r| r.as_i64())
                .unwrap_or_default();
            let outcome = params
                .get("outcome")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            match state.mux.permission_reply(request_id, outcome).await {
                Ok(()) => Ok(serde_json::Value::Null),
                Err(crate::session_mux::MuxError::AlreadyResolved) => {
                    Err("permission request already resolved".to_string())
                }
                Err(error) => Err(error.to_string()),
            }
        }
        // The one method with real behavior already: list the registry.
        "_buran/hubListSessions" => {
            let sessions = state.registry.list().await;
            Ok(serde_json::json!({ "sessions": sessions }))
        }
        other => Err(format!("method not found: {other}")),
    }
}

async fn mint_session_id(conn: &Arc<Mutex<PerConnection>>) -> String {
    let mut conn = conn.lock().await;
    conn.next_id += 1;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!("hub-{now}-{}", conn.next_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    use buran_hub_client::transport::SocketConnection;

    /// A subscriber's `initialize` with fs client capabilities registers
    /// it with the delegator: `has_fs_delegate()` flips, and the
    /// advertisement would then declare fs to spawned agents.
    #[tokio::test]
    async fn initialize_registers_subscriber_fs_capabilities() {
        let state = HubState::new(crate::registry::Registry::new().handle());
        assert!(!state.delegator.has_fs_delegate());

        let conn = Arc::new(Mutex::new(PerConnection {
            next_id: 0,
            client_label: next_client_label().to_string(),
            sessions: std::collections::HashMap::new(),
        }));
        let params = serde_json::json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": { "readTextFile": true, "writeTextFile": true },
            },
        });
        let responder: crate::capabilities::Responder = Arc::new(|_m, _p| {
            Box::pin(async { Err("test responder".to_string()) })
                as Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
        });
        let result = dispatch("initialize", &params, &state, &conn, &responder)
            .await
            .expect("initialize succeeds");
        assert_eq!(result["protocolVersion"], 1);

        assert!(
            state.delegator.has_fs_delegate(),
            "initialize with fs caps must register the subscriber"
        );
        assert!(!state.delegator.has_terminal_delegate());

        // And the advertisement is now honest about it.
        let advertised = crate::capabilities::advertise(&state.delegator);
        assert!(advertised.fs.read_text_file);
    }

    /// `initialize` without capabilities registers a capability-less
    /// subscriber — it must NOT flip the delegator.
    #[tokio::test]
    async fn initialize_without_capabilities_registers_nothing() {
        let state = HubState::new(crate::registry::Registry::new().handle());
        let conn = Arc::new(Mutex::new(PerConnection {
            next_id: 0,
            client_label: next_client_label().to_string(),
            sessions: std::collections::HashMap::new(),
        }));
        let responder: crate::capabilities::Responder = Arc::new(|_m, _p| {
            Box::pin(async { Err("test responder".to_string()) })
                as Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
        });
        dispatch(
            "initialize",
            &serde_json::json!({ "protocolVersion": 1 }),
            &state,
            &conn,
            &responder,
        )
        .await
        .unwrap();
        assert!(!state.delegator.has_fs_delegate());
    }

    #[tokio::test]
    async fn reject_second_hub_on_live_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("hub.sock");
        let record = dir.path().join("hub.json");
        let first_registry = crate::registry::Registry::new().handle();
        let record_clone = record.clone();
        let first = tokio::spawn({
            let socket = socket.clone();
            async move { run_with(&socket, &record_clone, first_registry).await }
        });
        let mut conn = None;
        for _ in 0..50 {
            if let Ok(c) = SocketConnection::connect_unix(&socket).await {
                conn = Some(c);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let _conn = conn.expect("first hub did not accept connections");

        // A second hub on the same path must refuse to start...
        let second = run_with(
            &socket,
            &dir.path().join("other.json"),
            RegistryHandle::default(),
        )
        .await;
        let error = second.unwrap_err();
        assert!(error.to_string().contains("already listening"), "{error}");

        // ...and the first hub must still answer (its socket was not stolen).
        let mut conn = SocketConnection::connect_unix(&socket)
            .await
            .expect("first hub unreachable after takeover attempt");
        let result = conn
            .send(buran_hub_client::protocol::HubRequest::ListSessions)
            .await
            .unwrap();
        assert_eq!(result["sessions"], serde_json::json!([]));

        first.abort();
    }

    /// End-to-end through a real bound socket path: handshake, dispatch,
    /// registry visible. Uses the client `SocketConnection` exactly like
    /// production.
    #[tokio::test]
    async fn serves_list_sessions_over_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("hub.sock");
        let registry = crate::registry::Registry::new().handle();
        let record = dir.path().join("hub.json");
        let registry_for_assert = registry.clone();
        let record_clone = record.clone();
        let task = tokio::spawn({
            let socket = socket.clone();
            async move { run_with(&socket, &record_clone, registry).await }
        });

        // Poll for readiness: bind happens before the state file write.
        let mut conn = None;
        for _ in 0..50 {
            if let Ok(c) = SocketConnection::connect_unix(&socket).await {
                conn = Some(c);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let mut conn = conn.expect("hub did not accept connections");

        // Empty registry lists empty.
        let result = conn
            .send(buran_hub_client::protocol::HubRequest::ListSessions)
            .await
            .unwrap();
        assert_eq!(result["sessions"], serde_json::json!([]));

        // A live registry entry appears in the listing.
        registry_for_assert
            .upsert(crate::registry::SessionEntry {
                id: "s1".into(),
                cwd: "/tmp/proj".into(),
                agent_bin: "buran serve".into(),
                state: SessionState::Live,
            })
            .await;
        let result = conn
            .send(buran_hub_client::protocol::HubRequest::ListSessions)
            .await
            .unwrap();
        assert_eq!(result["sessions"][0]["id"], "s1");

        // `session/cancel` for an unknown session answers promptly with a
        // JSON-RPC error (wired to the mux's cancel) — never a hang.
        let outcome = conn
            .send(buran_hub_client::protocol::HubRequest::Cancel {
                session_id: "missing".into(),
            })
            .await;
        assert!(
            outcome.is_err(),
            "unknown session cancel must error: {outcome:?}"
        );

        // Graceful shutdown removes the state record: the running task is
        // aborted here, so instead assert the record exists with a live
        // pid while the server runs, and that remove() clears it.
        let text = std::fs::read_to_string(&record).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["pid"], u64::from(std::process::id()));
        state_file::remove(Some(&record)).unwrap();
        drop(conn);
        task.abort();
    }
}
