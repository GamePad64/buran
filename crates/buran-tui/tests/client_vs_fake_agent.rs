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

/// The real thin-agent binary (not a bin of this crate): built on
/// demand, same empirical pattern as the hub tests.
fn buran_agent_bin() -> std::path::PathBuf {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf();
    let status = std::process::Command::new("cargo")
        .current_dir(&root)
        .args([
            "build",
            "-p",
            "buran",
            "--bin",
            "buran-agent",
            "--no-default-features",
        ])
        .status()
        .expect("spawn cargo build for buran-agent");
    assert!(status.success(), "buran-agent build failed: {status}");
    root.join("target/debug/buran-agent")
}

impl TestHub {
    async fn spawn() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Hermetic PATH: the hub's session/new resolves the agent via
        // default_agent_bin (PATH-first), and a dev machine may carry a
        // STALE installed buran (pre-`--acp`) that the spawn fails
        // against. A canned-handshake stub keeps the fixture
        // agent-agnostic; the tempdir is leaked so the stub outlives the
        // test's spawn window (process-per-test makes the leak free).
        {
            let stub_dir = dir.path().join("stub-bin");
            std::fs::create_dir_all(&stub_dir).unwrap();
            // A shim `buran` that execs the REAL buran-agent (accepts
            // `serve --acp`): the child must be a genuine ACP server —
            // the TUI catalog test depends on the child writing a real
            // transcript into the (isolated) store.
            let agent_bin = buran_agent_bin();
            let stub = stub_dir.join("buran");
            std::fs::write(
                &stub,
                format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", agent_bin.display()),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let old_path = std::env::var("PATH").unwrap_or_default();
            unsafe {
                std::env::set_var("PATH", format!("{}:{old_path}", stub_dir.display()));
                // Isolate the catalog store too: the hub's catalog scan
                // reads the default store root; without this the test
                // sees the developer's real sessions.
                std::env::set_var("XDG_STATE_HOME", dir.path().join("state"));
            }
            // Keep the stub dir alive for the process lifetime: the
            // session/new spawn re-stats the stub from PATH later, after
            // the fixture's tempdir would otherwise have been deleted.
            // Leak an owned copy of the path (the tempdir itself still
            // deletes its EMPTY dir at scope end — harmless for the
            // already-pinned file inside).
            std::mem::forget(stub_dir);
        }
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
