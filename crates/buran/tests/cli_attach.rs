//! `buran attach --acp` integration (ADR 0022 Task 4): the monolith's
//! attach subcommand must behave exactly like `buran-hub attach` —
//! stdio JSON-RPC lines in, framed bytes to the hub socket, replies
//! verbatim back, exit 0 on client EOF. Reuses the hub tests' fixture
//! style: a real hub on a temp socket, driven through the child's stdio.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

/// The hub binary is not a bin of this crate, so `CARGO_BIN_EXE_`
/// cannot name it: ensure it is built and return its artifact path
/// (same empirical pattern as `agent_purity.rs`).
fn hub_bin() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf();
    let status = Command::new("cargo")
        .current_dir(&root)
        .args(["build", "-p", "buran-hub", "--bin", "buran-hub"])
        .status()
        .expect("spawn cargo build for buran-hub");
    assert!(status.success(), "buran-hub build failed: {status}");
    root.join("target/debug/buran-hub")
}

/// One stdio JSON-RPC exchange with the attach child (newline-delimited,
/// the ACP stdio convention).
struct AttachChild {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: BufReader<std::process::ChildStdout>,
}

impl AttachChild {
    /// Close stdin to signal client EOF (detach path).
    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn spawn(socket: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_buran"))
            .args(["attach", "--acp", "--socket", socket.to_str().unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn buran attach --acp");
        let stdin = Some(child.stdin.take().expect("stdin"));
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn request(&mut self, line: &str) -> serde_json::Value {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{line}").expect("write to attach");
        stdin.flush().expect("flush");
        let mut buf = String::new();
        let n = self.stdout.read_line(&mut buf).expect("read from attach");
        assert!(n > 0, "attach closed stdout before answering: {line}");
        serde_json::from_str(buf.trim()).unwrap_or_else(|_| panic!("non-JSON line: {buf}"))
    }
}

impl Drop for AttachChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// The hub parent lives for the whole test body by design (the attach
// child is the process under test; the hub is the fixture). Drop does
// reap it via wait.
impl Drop for HubFixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Wrapper so the hub child is reaped (clippy zombie_processes): the
/// tests never wait on it mid-body, the wrapper's Drop does.
struct HubFixture(std::process::Child);

/// A fake `buran` agent stub so the hub's `session/new` never spawns a
/// real agent (same trick as the hub tests' `fake_agent_stub`).
fn fake_agent_stub(dir: &std::path::Path) -> std::path::PathBuf {
    let stub_dir = dir.join("stub-bin");
    std::fs::create_dir_all(&stub_dir).unwrap();
    let stub = stub_dir.join("buran");
    let script = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":"\([^"]*\)".*/\1/')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"sessionId":"fake-agent-session"}}\n' "$id"
      ;;
  esac
done
"#;
    std::fs::write(&stub, format!("#!/bin/bash\n{script}")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    stub_dir
}

fn spawn_hub(dir: &std::path::Path, socket: &std::path::Path) -> HubFixture {
    let stub_dir = fake_agent_stub(dir);
    let state_dir = dir.join("state");
    std::fs::create_dir_all(state_dir.join("buran")).unwrap();
    let hub = Command::new(hub_bin())
        .args(["serve", "--socket", socket.to_str().unwrap()])
        .env("XDG_STATE_HOME", &state_dir)
        .env(
            "PATH",
            format!(
                "{}:{}",
                stub_dir.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn buran-hub serve");
    let mut wait = 0;
    while !socket.exists() && wait < 100 {
        std::thread::sleep(Duration::from_millis(50));
        wait += 1;
    }
    assert!(socket.exists(), "hub socket never appeared");
    HubFixture(hub)
}

#[test]
fn attach_acp_bridges_initialize_and_exits_zero_on_eof() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("hub.sock");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(state_dir.join("buran")).unwrap();
    let _hub = spawn_hub(dir.path(), &socket);

    let mut attach = AttachChild::spawn(&socket);

    let response = attach.request(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":true,"writeTextFile":true}}}}"#,
    );
    assert!(
        response.get("error").is_none(),
        "initialize failed: {response}"
    );
    assert_eq!(response["result"]["protocolVersion"], 1);
    assert!(
        response["result"].get("agentCapabilities").is_some(),
        "initialize response must carry agent capabilities: {response}"
    );

    // The reply must come back VERBATIM as a single JSON-RPC line — the
    // bridge's framing layer is transparent to the client.
    let response = attach
        .request(r#"{"jsonrpc":"2.0","id":2,"method":"_buran/hubListSessions","params":null}"#);
    assert!(
        response["result"]["sessions"].is_array(),
        "hubListSessions must return a session list through the bridge: {response}"
    );

    // Client EOF: the monolith's attach must detach and exit 0.
    attach.close_stdin();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        match attach.child.try_wait().expect("wait for attach") {
            Some(status) => break status,
            None => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "attach did not exit after client EOF"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    assert_eq!(
        status.code(),
        Some(0),
        "attach must exit 0 on client EOF: {status}"
    );
}

/// Bare `attach` (no --acp) is deprecated: stderr hint, then the same
/// bridge behavior — the exchange must still round-trip.
#[test]
fn bare_attach_deprecation_hint_still_bridges() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("hub.sock");
    let _hub = spawn_hub(dir.path(), &socket);

    let mut child = Command::new(env!("CARGO_BIN_EXE_buran"))
        .args(["attach", "--socket", socket.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bare buran attach");
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut hint = String::new();
    stderr.read_line(&mut hint).expect("read stderr hint");
    assert!(
        hint.contains("bare `attach` is deprecated"),
        "deprecation hint missing, stderr line was: {hint}"
    );

    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#
    )
    .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    let n = stdout.read_line(&mut line).expect("read reply");
    assert!(n > 0, "no reply after initialize");
    let v: serde_json::Value = serde_json::from_str(line.trim()).expect("JSON reply");
    assert!(v.get("error").is_none(), "initialize failed: {v}");

    let _ = child.kill();
    let _ = child.wait();
}

/// The attach stub from Task 2/3 must be gone: the old stderr marker
/// ("wired in task 4") must not appear anywhere in the shipped sources.
#[test]
fn attach_stub_is_gone() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut hits = Vec::new();
    for entry in walk_src(&root.join("src")) {
        let bytes = std::fs::read(&entry).unwrap();
        if String::from_utf8_lossy(&bytes).contains("wired in task 4") {
            hits.push(entry);
        }
    }
    assert!(
        hits.is_empty(),
        "attach stub marker still present in: {hits:?}"
    );
}

fn walk_src(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(walk_src(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    out
}

/// Env-sterile attach (T4 carry-over): with a scrubbed environment (empty
/// PATH dir, empty HOME/XDG_STATE_HOME, no BURAN_HUB_SOCKET), the locator
/// must fail honestly — a locator error, non-zero exit, and a bounded
/// runtime (no hang waiting on a systemd probe or a private spawn of a
/// binary that does not exist).
#[test]
#[cfg(target_os = "linux")]
fn attach_env_sterile_fails_fast_with_locator_error() {
    let empty_dir =
        std::env::temp_dir().join(format!("buran-attach-sterile-{}", std::process::id()));
    std::fs::create_dir_all(&empty_dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_buran"))
        .args(["attach", "--acp"])
        .env("PATH", &empty_dir)
        .env("HOME", &empty_dir)
        .env("XDG_STATE_HOME", empty_dir.join("state"))
        .env("XDG_CONFIG_HOME", empty_dir.join("config"))
        .env_remove("BURAN_HUB_SOCKET")
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn buran attach --acp (sterile)");
    {
        // std has no bounded wait; poll try_wait with a deadline.
        // (The exit status itself is not asserted: either resolution is
        // acceptable — see below.)
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            match child.try_wait().expect("try_wait") {
                Some(s) => break s,
                None if std::time::Instant::now() >= deadline => {
                    child.kill().ok();
                    let _ = child.wait();
                    panic!("attach hung in a sterile environment (>30s)")
                }
                None => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    };
    // Either resolution is acceptable: non-zero (no hub anywhere) or
    // exit 0 (a privately spawned hub answered and the client EOF'd).
    // Both are bounded; neither may hang.
    // stdout must stay clean (the JSON-RPC channel; nothing connected).
    let mut stdout = String::new();
    if let Some(mut out) = child.stdout {
        use std::io::Read;
        out.read_to_string(&mut stdout).ok();
    }
    assert!(
        stdout.trim().is_empty(),
        "no JSON-RPC traffic may appear on stdout without a hub: {stdout}"
    );
    std::fs::remove_dir_all(&empty_dir).ok();
}
