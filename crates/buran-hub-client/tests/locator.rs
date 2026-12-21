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

// --- Task 5: `buran://hub?…` URL dispatch over connectome ---

// Gated: this test dials a real ConnectomeRuntime, which needs the sibling
// connectome crates (ADR 0016's no-sibling CI path skips it).
#[cfg(feature = "connectome")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn buran_url_dispatch_dials_connectome_and_returns_provenance() {
    use buran_connectome::runtime::{ConnectomeRuntime, RuntimeConfig};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let cfg = |name: &str| {
        RuntimeConfig::new()
            .seed_dir(dir.path().join(name))
            .mdns(false)
            .px_secs(0)
            .nat(false)
    };
    let (hub, _) = ConnectomeRuntime::start(cfg("hub")).await.unwrap();
    let port = hub.local_addr().unwrap().port();
    let link = buran_connectome::link::HubLink {
        crypto_id: hub.crypto_id(),
        name: "test-hub".into(),
        v4: Some(format!("127.0.0.1:{port}")),
        v6: None,
        protocol_version: 1,
        extra: vec![("k".into(), "secret42".into())],
    };
    let url = link.encode();
    let expected_url = url.clone();

    // Hub half: accept one session, read the proof frame, answer the
    // dialect handshake, answer the client's first post-handshake request.
    // Joined with the client half (not detached): the hub runtime must
    // stay alive until the response frame has flushed.
    // The runtime is borrowed: an owned parameter dropped at fn end would
    // close the QUIC endpoint under the response frame before the client
    // reads it.
    async fn hub_half(
        hub: &buran_connectome::runtime::ConnectomeRuntime,
        url: String,
    ) -> anyhow::Result<()> {
        let (_peer, (mut reader, mut writer)) = hub
            .accept_session()
            .await
            .map_err(|e| anyhow::anyhow!("accept failed: {e}"))?;
        let frame = buran_hub_client::framing::read_frame(&mut reader)
            .await
            .map_err(|e| anyhow::anyhow!("read proof: {e}"))?;
        let proof: serde_json::Value = serde_json::from_slice(&frame)?;
        assert_eq!(proof["method"], "initialize");
        assert_eq!(
            proof["params"]["_buran/hubLink"], url,
            "proof must echo the scanned URL VERBATIM (k secret included)"
        );
        // Dialect byte follows the proof.
        let mut b = [0u8; 1];
        reader
            .read_exact(&mut b)
            .await
            .map_err(|e| anyhow::anyhow!("read dialect: {e}"))?;
        assert_eq!(b[0], buran_hub_client::framing::DIALECT_BYTE);
        writer
            .write_all(&[buran_hub_client::framing::DIALECT_BYTE])
            .await?;
        writer.flush().await?;
        // Answer the first post-handshake request with a hubLink result.
        let req = buran_hub_client::framing::read_frame(&mut reader)
            .await
            .map_err(|e| anyhow::anyhow!("read request: {e}"))?;
        let mut v: serde_json::Value = serde_json::from_slice(&req)?;
        v["result"] = serde_json::json!({"link": url, "name": "test-hub"});
        v.as_object_mut().unwrap().remove("method");
        buran_hub_client::framing::write_frame(&mut writer, &serde_json::to_vec(&v)?).await?;
        writer.flush().await?;
        Ok(())
    }

    // Client half: the production dispatch (quiet knobs; the locator's
    // runtime gets a fresh seed dir).
    async fn client_half(
        url: String,
        record: std::path::PathBuf,
        seed: std::path::PathBuf,
    ) -> (
        buran_hub_client::locator::LocatedConnection,
        HubProvenance,
        serde_json::Value,
    ) {
        let env = Env {
            connectome_seed_dir: Some(seed),
            connectome_quiet: true,
            ..Env::default()
        };
        let (mut conn, provenance) = locate_with_env(record, Some(Path::new(&url)), env)
            .await
            .expect("URL dispatch must dial the connectome link");
        // The first request is sent INSIDE this half: hub_half (joined
        // alongside) answers it, so sending after the join would deadlock.
        let result = conn
            .send(buran_hub_client::protocol::HubRequest::HubLink)
            .await
            .map_err(|e| anyhow::anyhow!("send failed: {e}"))
            .expect("request over connectome connection");
        (conn, provenance, result)
    }

    let (served, dialed) = tokio::join!(
        hub_half(&hub, expected_url),
        client_half(
            url.clone(),
            dir.path().join("record.json"),
            dir.path().join("client")
        ),
    );

    let (_conn, provenance, result) = dialed;
    match provenance {
        HubProvenance::RemoteConnectomeHub { name, .. } => assert_eq!(name, "test-hub"),
        other => panic!("expected RemoteConnectomeHub provenance, got {other:?}"),
    }

    assert_eq!(result["link"], url);
    served.expect("hub half");
}

// --- Task 5: agent-first resolver + `serve --acp --socket` with legacy retry ---

/// Stub that RECORDS the full argument vector it was invoked with (into
/// `<argv-file>.1`, `.2`, ...), binds the socket, and answers the
/// handshake — the shape probe for the consolidated `serve --acp
/// --socket` spawn.
fn write_recording_stub(dir: &Path) -> PathBuf {
    let bin = dir.join("recording-hub.py");
    std::fs::write(
        &bin,
        r#"#!/usr/bin/python3
import socket, os, sys, time, json
with open(os.environ['ARGV_LOG'], 'a') as f:
    f.write(json.dumps(sys.argv[1:]) + "\n")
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
async fn private_spawn_uses_monolith_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("argv.log");
    unsafe { std::env::set_var("ARGV_LOG", &log) };
    let stub = write_recording_stub(tmp.path());
    // The override hook is spawn-only; no state record participates.
    let (conn, prov) = buran_hub_client::locator::test_hooks::spawn_resolved_with_override(
        &stub,
        buran_hub_client::locator::test_hooks::HubShape::Monolith,
    )
    .await
    .unwrap();
    assert!(matches!(prov, HubProvenance::PrivateHub(_)));
    conn.close();
    let lines = std::fs::read_to_string(&log).unwrap();
    let args: Vec<Vec<String>> = lines
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(args.len(), 1, "one spawn, no retry: {args:?}");
    assert_eq!(args[0][0], "hub");
    assert_eq!(args[0][1], "serve");
    assert_eq!(args[0][2], "--socket");
    unsafe { std::env::remove_var("ARGV_LOG") };
}

#[tokio::test]
async fn private_spawn_skips_arg_rejected_candidate() {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("argv.log");
    unsafe { std::env::set_var("ARGV_LOG", &log) };
    // Shape-skewed stub: dies fast with clap's unknown-argument wording
    // (the ArgRejected marker) whatever it is given — the resolver must
    // mark it rejected, and the full spawn loop moves to the NEXT
    // candidate (the retry test below covers the single-candidate path).
    let bin = tmp.path().join("skewed-hub.py");
    std::fs::write(
        &bin,
        r#"#!/usr/bin/python3
import os, sys, json
with open(os.environ['ARGV_LOG'], 'a') as f:
    f.write(json.dumps(sys.argv[1:]) + "\n")
sys.stderr.write("error: unexpected argument '--socket' found\n")
sys.exit(2)
"#,
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(&bin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&bin, perms).unwrap();

    let result = buran_hub_client::locator::test_hooks::spawn_resolved_with_override(
        &bin,
        buran_hub_client::locator::test_hooks::HubShape::Legacy,
    )
    .await;
    assert!(
        matches!(
            result,
            Err(buran_hub_client::locator::LocateError::SpawnTimeout { .. })
        ),
        "single arg-rejected candidate => SpawnTimeout, got Ok(_)"
    );
    let lines = std::fs::read_to_string(&log).unwrap();
    let args: Vec<Vec<String>> = lines
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // Exactly ONE probe spawn (no blind retry of a rejected shape).
    assert_eq!(args.len(), 1, "one probe only: {args:?}");
    // Legacy shape: the argv prefix is bare "serve".
    assert_eq!(args[0][0], "serve");
    unsafe { std::env::remove_var("ARGV_LOG") };
}

#[tokio::test]
async fn private_spawn_does_not_retry_on_unrelated_death() {
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("argv.log");
    unsafe { std::env::set_var("ARGV_LOG", &log) };
    // A stub that ignores its arguments and dies fast with UNRELATED
    // stderr (e.g. a wrapper crashing on config): the shim must NOT
    // retry — no clap rejection marker — and the caller sees the honest
    // SpawnTimeout instead of a silent legacy relaunch.
    let bin = tmp.path().join("broken-hub.py");
    std::fs::write(
        &bin,
        r#"#!/usr/bin/python3
import os, sys, json
with open(os.environ['ARGV_LOG'], 'a') as f:
    f.write(json.dumps(sys.argv[1:]) + "\n")
sys.stderr.write("failed to open /etc/buran/broken-config.toml\n")
sys.exit(1)
"#,
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(&bin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&bin, perms).unwrap();

    let result = buran_hub_client::locator::test_hooks::spawn_resolved_with_override(
        &bin,
        buran_hub_client::locator::test_hooks::HubShape::Legacy,
    )
    .await;
    // The probe guard survives (no retry): the connect polling times out.
    assert!(
        matches!(
            result,
            Err(buran_hub_client::locator::LocateError::SpawnTimeout { .. })
        ),
        "expected SpawnTimeout, got Ok(_)"
    );
    let lines = std::fs::read_to_string(&log).unwrap();
    let args: Vec<Vec<String>> = lines
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(args.len(), 1, "probe only, NO legacy retry: {args:?}");
    unsafe { std::env::remove_var("ARGV_LOG") };
}

// --- Fix round 2, review M3: the REAL resolver against REAL binaries. ---
// No stubs on the argv path: the actual `buran` monolith is resolved and
// spawned exactly as production does, and its socket must answer the
// dialect handshake. This is the test that would have caught the
// dead-shape spawn (`serve --acp --socket` — no binary accepts it).

/// Build the workspace `buran` monolith (not a bin of this crate) and
/// return its artifact path (the empirical `cli_attach.rs` pattern).
fn buran_bin() -> std::path::PathBuf {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf();
    let status = std::process::Command::new("cargo")
        .current_dir(&root)
        .args(["build", "-p", "buran", "--bin", "buran"])
        .status()
        .expect("spawn cargo build for buran");
    assert!(status.success(), "buran monolith build failed: {status}");
    root.join("target/debug/buran")
}

#[tokio::test]
async fn real_resolver_spawns_real_monolith_hub() {
    // current_exe here is the TEST harness; its dir has no `buran`, so
    // the resolver falls through to the exe-dir candidates we control:
    // copy the real monolith next to a fake exe dir? current_exe cannot
    // be faked. Instead the PATH branch is exercised: put the real
    // monolith FIRST on PATH via a dir symlink/copy.
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir(&bin_dir).unwrap();
    let real = buran_bin();
    let link = bin_dir.join(exe_symlink_name("buran"));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real, &link).unwrap();
    #[cfg(not(unix))]
    std::fs::copy(&real, &link).unwrap();

    // PATH prepend: the candidate loop reads PATH directly (not the
    // parent's exec resolution), so this works.
    let old_path = std::env::var("PATH").unwrap_or_default();
    unsafe { std::env::set_var("PATH", format!("{}:{old_path}", bin_dir.display())) };

    // resolve_socket: candidates > systemd (no unit in tmp HOME) > private
    // spawn (on the resolver's OWN scratch socket — explicit/socket paths
    // only apply when something is already listening).
    unsafe {
        std::env::set_var("HOME", tmp.path());
        std::env::set_var("XDG_STATE_HOME", tmp.path().join("state"));
        std::env::set_var("XDG_CONFIG_HOME", tmp.path().join("config"));
    }
    unsafe { std::env::remove_var("BURAN_HUB_SOCKET") };

    let result = buran_hub_client::locator::resolve_socket(None).await;
    // Restore env BEFORE asserts (panic safety).
    unsafe { std::env::set_var("PATH", &old_path) };

    let (resolved, provenance) = result.expect("resolver must spawn the real monolith hub");
    assert!(
        matches!(provenance, HubProvenance::PrivateHub(_)),
        "expected private spawn, got {provenance:?}"
    );
    // THE assertion, redone by hand: the spawned REAL monolith must
    // answer the dialect handshake on its socket (resolve_socket already
    // proved it once; this re-proves it through an independent connect).
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::UnixStream::connect(&resolved)
        .await
        .expect("connect to the privately spawned hub");
    stream.write_all(b"J").await.expect("dialect byte");
    let mut buf = [0u8; 1];
    stream.read_exact(&mut buf).await.expect("dialect answer");
    assert_eq!(buf[0], b'J', "real monolith answers the handshake");
    drop(provenance); // kill the hub
}

/// The symlink/copy target name with the platform exe suffix.
fn exe_symlink_name(name: &str) -> String {
    let suffix = std::env::consts::EXE_SUFFIX;
    if suffix.is_empty() {
        name.to_string()
    } else {
        format!("{name}{suffix}")
    }
}
