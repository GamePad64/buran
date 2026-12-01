//! Locator tests: precedence (explicit > env > state record > systemd >
//! private spawn), dead-pid record handling, and private-spawn overridability
//! (the real buran-hub binary arrives with Task 4).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use buran_hub_client::locator::test_hooks::{
    Env, locate_with_env, record_socket_if_alive, spawn_with_override,
};
use buran_hub_client::locator::{HubProvenance, locate};

/// Binds a real unix socket at `path` and keeps it accepting for the test's
/// lifetime; a "dummy hub" only needs a listener (and must answer the
/// `b'J'` dialect handshake for `connect_unix` to succeed).
async fn spawn_dummy_hub(path: &Path) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            // Answer the b'J' handshake, then linger.
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut b = [0u8; 1];
            if stream.read_exact(&mut b).await.is_ok() && b[0] == b'J' {
                let _ = stream.write_all(b"J").await;
            }
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    })
}

/// Write an executable stub "hub" process: parses the real-hub argument
/// shape (`serve --socket <path>`), answers the handshake, and stays alive.
/// Used to exercise the private-spawn path without the real buran-hub
/// binary.
fn write_stub_hub(dir: &Path) -> PathBuf {
    let bin = dir.join("stub-hub.py");
    std::fs::write(
        &bin,
        r#"#!/usr/bin/python3
import socket, os, sys, time
p = sys.argv[sys.argv.index('--socket') + 1]
if os.path.exists(p): os.unlink(p)
s = socket.socket(socket.AF_UNIX)
s.bind(p)
s.listen(1)
while True:
    c, _ = s.accept()
    b = c.recv(1)
    if b == b'J': c.sendall(b'J')
    time.sleep(60)
"#,
    )
    .unwrap();
    let mut perms = std::fs::metadata(&bin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&bin, perms).unwrap();
    bin
}

#[tokio::test]
async fn explicit_path_wins() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("dummy.sock");
    let _guard = spawn_dummy_hub(&path).await;
    let (conn, prov) = locate(Some(&path)).await.unwrap();
    assert!(matches!(prov, HubProvenance::ExternalHub));
    conn.close();
}

#[tokio::test]
async fn env_var_used_when_no_explicit() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("env.sock");
    let _guard = spawn_dummy_hub(&path).await;
    // Each #[tokio::test] runs in its own process; no cross-test env races.
    // SAFETY: each #[tokio::test] is its own process and this is
    // single-threaded before the runtime spawns workers; no concurrent env reads.
    unsafe { std::env::set_var("BURAN_HUB_SOCKET", &path) };
    let (conn, prov) = locate(None).await.unwrap();
    assert!(matches!(prov, HubProvenance::ExternalHub));
    conn.close();
    unsafe { std::env::remove_var("BURAN_HUB_SOCKET") };
}

#[tokio::test]
async fn locator_ignores_dead_pid_record() {
    let tmp = tempfile::tempdir().unwrap();
    // Dead pid → the record's socket must be rejected outright.
    let record = tmp.path().join("hub.json");
    std::fs::write(
        &record,
        r#"{"socket": "/nonexistent/hub.sock", "pid": 999999999, "version": "1.0.0"}"#,
    )
    .unwrap();
    assert_eq!(record_socket_if_alive(&record), None);

    // Live pid (this process) → the socket path is surfaced.
    let live = tmp.path().join("hub-live.json");
    std::fs::write(
        &live,
        format!(
            r#"{{"socket": "/tmp/live.sock", "pid": {}, "version": "1.0.0"}}"#,
            std::process::id()
        ),
    )
    .unwrap();
    assert_eq!(
        record_socket_if_alive(&live),
        Some(PathBuf::from("/tmp/live.sock"))
    );

    // End-to-end: dead pid → record socket skipped → private spawn of the stub.
    let stub = write_stub_hub(tmp.path());
    let (conn, prov) = spawn_with_override(&record, &stub, &[]).await.unwrap();
    assert!(matches!(prov, HubProvenance::PrivateHub(_)));
    conn.close();
    // Dropping the connection does not kill the stub; the guard does.
    drop(prov);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn systemd_fake_starts_hub() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("systemd.sock");
    // State record points at the systemd-managed socket with our own (live) pid.
    let record = tmp.path().join("hub.json");
    std::fs::write(
        &record,
        format!(
            r#"{{"socket": {:?}, "pid": {}, "version": "1.0.0"}}"#,
            socket.display(),
            std::process::id()
        ),
    )
    .unwrap();

    // Fake systemctl: bind the candidate socket with a handshake-answering
    // listener, so the locator's post-start reconnect succeeds.
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("systemctl");
    let stub = write_stub_hub(tmp.path());
    std::fs::write(
        &fake,
        format!(
            // The spawned stub must not inherit the systemctl stdout/stderr
            // pipes: `.output()` waits for EOF on them, which never arrives
            // while the stub lives.
            "#!/bin/sh\nif [ \"$1\" = \"--user\" ] && [ \"$2\" = \"start\" ]; then\n  {} serve --socket {} >/dev/null 2>&1 &\nfi\nexit 0\n",
            stub.display(),
            socket.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&fake).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake, perms).unwrap();

    // Unit present → the locator attempts the systemd start.
    let unit_dir = tmp.path().join("systemd/user");
    std::fs::create_dir_all(&unit_dir).unwrap();
    std::fs::write(
        unit_dir.join("buran-hub.service"),
        "[Unit]\nDescription=fake\n",
    )
    .unwrap();

    // Note: the candidate socket is NOT pre-bound; the fake `systemctl start`
    // spawns the stub, which binds it — exactly what a real unit would do.
    // The systemd branch must therefore run before the reconnect succeeds.

    let (conn, prov) = locate_with_env(
        record,
        None,
        Env {
            path_prepend: Some(bin_dir),
            home: Some(tmp.path().to_path_buf()),
            unit_dir: Some(unit_dir),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(matches!(prov, HubProvenance::SystemdHub));
    conn.close();
}
