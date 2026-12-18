//! Client tests against a real hub (Task 12 seam): the TUI client module
//! attaches via `locator::locate` to a test hub spawned as a child, with
//! `BURAN_HUB_SOCKET` pointing at it. The hub's `session/new` registers
//! sessions without spawning an agent child (Task 5 ruling), and prompt
//! turns on unattached sessions error fast — so the tests here exercise
//! exactly what the hub v1 dialect carries to a subscriber: initialize,
//! session/new, `hubListSessions`, session/load errors, and the update
//! path (a permission broadcast answered by the client's reply channel).
//! Prompt-turn chunk streaming is covered by the mux-level mock tests in
//! `buran-hub` and the process-level e2e (Task 13).

use std::time::Duration;

use buran_tui::acp_client::AcpClient;

/// 10 s ceiling per wait: a hung handshake fails the test, not CI.
const TIMEOUT: Duration = Duration::from_secs(10);

/// An in-process hub on a temp socket with an isolated state dir. The
/// hub's `session/new` needs no agent child (registry entry only, Task 5
/// ruling), and running `buran_hub::server::run_with` as a background
/// task is cheaper and less flaky than spawning the hub binary — the
/// same in-process seam the hub crate's dispatch tests use.
struct TestHub {
    _dir: tempfile::TempDir,
    /// Aborted on drop (the server loop only selects on process signals,
    /// which a test cannot send portably; aborting the accept-loop task
    /// is the test-scoped stop).
    task: tokio::task::JoinHandle<()>,
    socket: std::path::PathBuf,
}

impl TestHub {
    async fn spawn() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("hub.sock");
        let record = dir.path().join("state").join("buran").join("hub.json");
        // The hub writes the record after binding but bails on failure —
        // a missing record dir would kill the just-accepted hub (the
        // serve_process test pre-creates the same dir for this reason).
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        let task = tokio::spawn({
            let socket = socket.clone();
            async move {
                let _ = buran_hub::server::run_with(
                    &socket,
                    &record,
                    buran_hub::registry::Registry::new().handle(),
                )
                .await;
            }
        });
        // Poll for readiness: bind happens before the state file write
        // (the hub crate's own integration-test pattern).
        let mut ready = false;
        for _ in 0..100 {
            if socket.exists() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ready, "hub socket never appeared");
        TestHub {
            _dir: dir,
            task,
            socket,
        }
    }
}

impl Drop for TestHub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Guards the process-global `BURAN_HUB_SOCKET` across the tests that
/// exercise the env seam: the test harness runs test fns on parallel
/// threads in one process, and a racing `set_var` would point one test's
/// client at another test's hub (which then aborts → broken pipe).
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Attach with `BURAN_HUB_SOCKET` pointing at the test hub (the exact
/// seam the brief pins: env-override locates, TUI client module lists and
/// attaches). The env var is set and unset under `ENV_LOCK`; the lock is
/// held only across the locate window (the client keeps its own socket
/// connection afterwards).
async fn client_with_env(socket: &std::path::Path) -> AcpClient {
    let _guard = ENV_LOCK.lock().await;
    // SAFETY: set_var is process-global; serialized by ENV_LOCK, and no
    // other code in this process reads the variable.
    unsafe { std::env::set_var("BURAN_HUB_SOCKET", socket) };
    let (client, _fork_note) = AcpClient::spawn(None, None, None)
        .await
        .expect("attach to test hub");
    unsafe { std::env::remove_var("BURAN_HUB_SOCKET") };
    drop(_guard);
    client
}

#[tokio::test(flavor = "current_thread")]
async fn tui_attaches_and_lists_hub_sessions() {
    let hub = TestHub::spawn().await;
    let client = client_with_env(&hub.socket).await;

    // A session created through a second raw subscriber shows up in the
    // TUI's picker catalog.
    let mut raw = buran_hub_client::transport::SocketConnection::connect_unix(&hub.socket)
        .await
        .expect("second subscriber connects");
    let _ = raw
        .send(buran_hub_client::protocol::HubRequest::Initialize {
            protocol_version: 1,
            client_capabilities: serde_json::json!({}),
        })
        .await
        .expect("initialize");
    let new = raw
        .send(buran_hub_client::protocol::HubRequest::NewSession(
            buran_hub_client::protocol::SessionNewParams {
                cwd: "/tmp/proj".into(),
                mcp_servers: Vec::new(),
            },
        ))
        .await
        .expect("session/new");
    let created = new["sessionId"].as_str().unwrap().to_string();

    let catalog = tokio::time::timeout(TIMEOUT, client.list_sessions())
        .await
        .expect("list timed out")
        .expect("list failed");
    assert!(
        catalog
            .iter()
            .any(|r| r.id == created && r.cwd == "/tmp/proj"),
        "created session must appear in the TUI catalog: {catalog:?}"
    );

    client.shutdown();
}

#[tokio::test(flavor = "current_thread")]
async fn fresh_session_spawn_and_switch_to_unknown_errors_without_loss() {
    let hub = TestHub::spawn().await;
    let client = client_with_env(&hub.socket).await;

    // Fresh spawn minted a hub session id.
    let current = client
        .current_session_id()
        .expect("fresh session id present");
    assert!(current.starts_with("hub-"), "hub-minted id: {current}");

    // Switching to an unknown session fails loudly and leaves the
    // current session untouched (the rollback anchor).
    let error = client
        .switch_session("no-such-session".into())
        .await
        .expect_err("unknown-session load must fail");
    assert!(
        error.to_string().contains("no-such-session"),
        "error names the session: {error}"
    );
    assert_eq!(client.current_session_id().as_deref(), Some(&*current));

    client.shutdown();
}

#[tokio::test(flavor = "current_thread")]
async fn permission_reply_maps_to_the_hub_dispatch() {
    let hub = TestHub::spawn().await;

    // The full broadcast→question→answer round-trip needs an attached
    // agent emitting a permission request (Task 13 e2e); what this test
    // pins is that the client's reply shape is a valid hub dispatch: a
    // `_buran/permissionReply` for an unknown request id comes back as a
    // JSON-RPC error (AlreadyResolved), never a hang or a silent drop.
    let mut conn = buran_hub_client::transport::SocketConnection::connect_unix(&hub.socket)
        .await
        .expect("connect");
    let _ = conn
        .send(buran_hub_client::protocol::HubRequest::Initialize {
            protocol_version: 1,
            client_capabilities: serde_json::json!({}),
        })
        .await
        .expect("initialize");
    let result = conn
        .send(buran_hub_client::protocol::HubRequest::PermissionReply {
            request_id: 999,
            outcome: serde_json::json!({ "kind": "allow_once" }),
        })
        .await;
    let error = result.expect_err("unknown permission id must error");
    assert!(
        error.to_string().contains("already resolved"),
        "hub names the resolution state: {error}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn resume_of_unknown_session_fails_loudly() {
    let hub = TestHub::spawn().await;
    // Serialize with the other env-seam test (process-global variable).
    let _guard = ENV_LOCK.lock().await;
    // SAFETY: see `client_with_env` — ENV_LOCK serializes all readers.
    unsafe { std::env::set_var("BURAN_HUB_SOCKET", &hub.socket) };
    let result = AcpClient::spawn(None, Some("ghost".into()), None).await;
    unsafe { std::env::remove_var("BURAN_HUB_SOCKET") };
    drop(_guard);
    let error = match result {
        Err(error) => error,
        Ok((client, _)) => {
            client.shutdown();
            panic!("resuming an unknown session must not succeed");
        }
    };
    assert!(
        error.to_string().contains("ghost"),
        "the load error names the session: {error}"
    );
}

/// Fake agent that answers a prompt with a chunk, then idles: the prompt
/// request never resolves until `session/cancel` arrives. Exercises the
/// TUI's cancel path end-to-end: the notification must reach the agent,
/// and the turn must resolve with `Cancelled`.
fn fake_agent_with_cancel() -> String {
    r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":"\([^"]*\)".*/\1/')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"sessionId":"fake-session-1"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fake-session-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"streaming..."}}}}\n'
      # Idle until session/cancel arrives; then answer the prompt.
      while IFS= read -r line2; do
        case "$line2" in
          *'"method":"session/cancel"'*)
            printf '{"jsonrpc":"2.0","id":"%s","result":{"stopReason":"cancelled"}}\n' "$id"
            ;;
        esac
      done
      ;;
  esac
done
"#
    .to_string()
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_delivers_the_notification_and_the_turn_resolves_cancelled() {
    let client = AcpClient::spawn(
        &format!("bash -c {}", shell_quote(&fake_agent_with_cancel())),
        None,
        None,
    )
    .await
    .expect("spawn");

    let mut turn = client.prompt_detached("long running".into());
    // The fake confirms the turn started with a chunk; cancel after it.
    let event = tokio::time::timeout(TIMEOUT, client.next_event())
        .await
        .expect("chunk event timed out")
        .expect("connection closed");
    assert!(
        matches!(event, ClientEvent::Text(_)),
        "first chunk: {event:?}"
    );

    client.cancel();

    let stop = tokio::time::timeout(TIMEOUT, turn.stop_reason())
        .await
        .expect("turn did not resolve after cancel")
        .expect("turn failed");
    assert_eq!(stop, StopReason::Cancelled);

    client.shutdown();
}
