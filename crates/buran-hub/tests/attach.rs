//! `buran-hub attach` integration: spawn a real hub on a temp socket, then
//! spawn `buran-hub attach --socket <tmp>` as a child and drive ACP-ish
//! JSON-RPC over the child's stdio exactly like Zed would. Asserts the
//! `initialize` round-trip carries the hub's agent capabilities and that
//! `_buran/hubListSessions` reflects sessions created through the bridge.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// One stdio JSON-RPC exchange with the attach child (newline-delimited,
/// the ACP stdio convention).
struct AttachChild {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: BufReader<std::process::ChildStdout>,
}

impl AttachChild {
    /// Close stdin to signal client EOF (detach path).
    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn spawn(socket: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_buran-hub"))
            .args(["attach", "--socket", socket.to_str().unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn buran-hub attach");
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
        // The bridge answers synchronously per request; the child is local
        // and the hub answers promptly, so a blocking read is fine — the
        // surrounding test binary is what detects a hang via panic.
        let n = self.stdout.read_line(&mut buf).expect("read from attach");
        assert!(n > 0, "attach closed stdout before answering: {line}");
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(buf.trim()) {
            return v;
        }
        unreachable!("attach sent a non-JSON line: {buf}");
    }
}

impl Drop for AttachChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A fake `buran` agent: answers `initialize` and `session/new` with
/// canned JSON (the `session/new` path now SPAWNS an agent child, Task
/// 13; this stub keeps the bridge test agent-agnostic — the real
/// handshake is e2e.rs's job).
fn fake_agent_stub(dir: &std::path::Path) -> std::path::PathBuf {
    let stub_dir = dir.join("stub-bin");
    std::fs::create_dir_all(&stub_dir).unwrap();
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
    let stub = stub_dir.join("buran");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/bash
{script}"
        ),
    )
    .unwrap();
    // Cover BOTH names default_agent_bin resolves: `buran-agent`
    // (PATH-first) and legacy `buran`. Without the agent-name alias a
    // REAL installed buran-agent on the machine's PATH shadows the stub
    // and the test exercises the wrong binary.
    std::fs::hard_link(&stub, stub_dir.join("buran-agent")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    stub_dir
}

#[test]
fn attach_bridges_initialize_and_lists_hub_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("hub.sock");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(state_dir.join("buran")).unwrap();
    let stub_dir = fake_agent_stub(dir.path());

    let mut hub = Command::new(env!("CARGO_BIN_EXE_buran-hub"))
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

    let mut attach = AttachChild::spawn(&socket);

    // Zed-style initialize: fs-capable client.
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

    // Create a session through the bridge (owner flag path), then list.
    let response = attach
        .request(r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp/proj"}}"#);
    let session_id = response["result"]["sessionId"]
        .as_str()
        .expect("sessionId in response")
        .to_string();

    let response = attach
        .request(r#"{"jsonrpc":"2.0","id":3,"method":"_buran/hubListSessions","params":null}"#);
    let sessions = response["result"]["sessions"].as_array().expect("sessions");
    assert!(
        sessions
            .iter()
            .any(|s| s["id"] == serde_json::json!(session_id)),
        "created session must be listed: {response}"
    );

    // Client EOF: the bridge must detach and exit 0 (graceful, not killed).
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

    // The hub keeps running after the subscriber detaches.
    let mut probe = Command::new(env!("CARGO_BIN_EXE_buran-hub"))
        .args(["attach", "--socket", socket.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("re-attach after first client left");
    {
        use std::io::Write as _;
        let mut stdin = probe.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"_buran/hubListSessions","params":null}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let mut out = String::new();
    let reader = BufReader::new(probe.stdout.take().unwrap());
    for line in reader.lines() {
        let line = line.unwrap();
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line)
            && v["id"] == 1
        {
            out = line;
            break;
        }
    }
    assert!(
        out.contains(&session_id),
        "session must survive subscriber detach: {out}"
    );
    let _ = probe.kill();
    let _ = probe.wait();

    // Shut the hub down cleanly.
    unsafe {
        libc_kill(hub.id() as i32, 15);
    }
    let _ = hub.wait();
}

unsafe fn libc_kill(pid: i32, sig: i32) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe {
        kill(pid, sig);
    }
}
