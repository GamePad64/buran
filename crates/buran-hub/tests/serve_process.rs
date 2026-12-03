//! Process-level integration test: spawn the real `buran-hub serve`
//! binary, drive it with the client `HubConnection` over a real unix
//! socket, and verify the `hub.json` lifecycle (written with a live pid,
//! removed on SIGTERM).

use std::time::Duration;

use buran_hub_client::protocol::HubRequest;
use buran_hub_client::transport::SocketConnection;

fn wait_for_socket(socket: &std::path::Path) -> bool {
    for _ in 0..100 {
        if socket.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn serve_writes_record_and_answers_then_sigterm_removes_it() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("hub.sock");
    // The record path is overridden via XDG_STATE_HOME so the test never
    // touches the user's real state directory.
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(state_dir.join("buran")).unwrap();
    let record = state_dir.join("buran").join("hub.json");

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_buran-hub"))
        .args(["serve", "--socket", socket.to_str().unwrap()])
        .env("XDG_STATE_HOME", &state_dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn buran-hub serve");

    assert!(wait_for_socket(&socket), "hub socket never appeared");
    assert!(record.exists(), "hub.json was not written");

    let text = std::fs::read_to_string(&record).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    let pid = parsed["pid"].as_u64().expect("pid field");
    assert_eq!(pid, u64::from(child.id()));
    assert_eq!(
        parsed["socket"],
        serde_json::json!(socket.display().to_string())
    );

    // Drive the hub through the production client transport.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut conn = SocketConnection::connect_unix(&socket)
            .await
            .expect("connect + dialect handshake");
        let result = conn
            .send(HubRequest::ListSessions)
            .await
            .expect("ListSessions");
        assert_eq!(result["sessions"], serde_json::json!([]));
    });

    // SIGTERM → graceful shutdown → record removed.
    unsafe {
        libc_kill(pid as i32, 15);
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while record.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!record.exists(), "hub.json survived SIGTERM");
    // The hub handles SIGTERM gracefully and exits 0 (record removal ran —
    // asserted above); anything else means the shutdown path broke.
    let status = child.wait().expect("wait for hub");
    assert_eq!(
        status.code(),
        Some(0),
        "hub did not shut down cleanly on SIGTERM: {status}"
    );
}

/// signal(pid, SIGTERM) without a libc dependency (mirrors the locator's
/// no-libc rule).
unsafe fn libc_kill(pid: i32, sig: i32) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: plain syscall wrapper, valid pid from the child handle.
    unsafe {
        kill(pid, sig);
    }
}
