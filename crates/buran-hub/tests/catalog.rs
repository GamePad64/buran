//! Session catalog (Task 5, ADR 0020): `_buran/hubListSessions` merges the
//! disk store scan with the in-memory registry. The disk store is the
//! record — a transcript written directly into the store (no hub
//! involvement) must appear as an archived row; a hub-created session
//! must appear live with its hub id.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// One stdio JSON-RPC exchange with the attach child (newline-delimited;
/// same dialect tests/attach.rs uses).
struct AttachChild {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: BufReader<std::process::ChildStdout>,
}

impl AttachChild {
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
        {
            let stdin = self.stdin.as_mut().expect("stdin open");
            writeln!(stdin, "{line}").expect("write to attach");
            stdin.flush().expect("flush");
        }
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

/// A fake `buran` agent: answers `initialize` and `session/new` with
/// canned JSON (same stub as tests/attach.rs — the catalog test is
/// agent-agnostic; the real handshake is e2e.rs's job).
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
    std::fs::write(&stub, format!("#!/bin/bash\n{script}")).unwrap();
    // Cover BOTH names default_agent_bin resolves (`buran-agent`
    // PATH-first, legacy `buran`) so a real installed buran-agent on the
    // machine's PATH cannot shadow the stub.
    std::fs::hard_link(&stub, stub_dir.join("buran-agent")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    stub_dir
}

/// Write a transcript directly into the store the hub will scan (the
/// `XDG_STATE_HOME` override is the same resolution the spawned agent
/// children use via `Store::default_root()`).
fn seed_store(state_dir: &std::path::Path, title: &str) -> String {
    let store = buran_core::store::Store::new(state_dir.join("buran/sessions"));
    let mut file = store
        .create(buran_core::session::SessionHead {
            model: "mock-model".into(),
            provider: "mock".into(),
            started_at: buran_core::store::timestamp_now(),
            cwd: "/foreign/proj".into(),
            forked_from: None,
            subagent_of: None,
            project_id: None,
        })
        .expect("create transcript");
    let id = file.id().to_string();
    file.append(&buran_core::atif::AtifRecord::Event {
        session_id: Some(id.clone()),
        trajectory_id: Some(id.clone()),
        event: Box::new(buran_core::atif::TrajectoryEvent {
            event_id: "seed-user".into(),
            timestamp: buran_core::store::timestamp_now(),
            response_id: None,
            branch: None,
            trajectory: None,
            step: Some(Box::new(buran_core::atif::Step {
                step_id: None,
                source: buran_core::atif::Source::User,
                start_time: None,
                end_time: None,
                content: Some(vec![buran_core::atif::ContentPart {
                    ty: Some("text".into()),
                    text: Some(title.into()),
                }]),
                actions: None,
                compaction: None,
                stop_reason: None,
                error: None,
                metrics: None,
            })),
            action: None,
        }),
    })
    .expect("append user step");
    id
}

fn list_sessions(client: &mut AttachChild, id: u64) -> Vec<serde_json::Value> {
    let reply = client.request(&format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"_buran/hubListSessions","params":null}}"#
    ));
    assert!(
        reply.get("error").is_none(),
        "hubListSessions failed: {reply}"
    );
    reply["result"]["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("sessions array missing: {reply}"))
        .to_vec()
}

#[test]
fn closed_and_foreign_sessions_appear_in_listing() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("hub.sock");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(state_dir.join("buran")).unwrap();
    let stub_dir = fake_agent_stub(dir.path());

    // 1. A transcript with NO hub involvement: plain store row.
    let foreign_id = seed_store(&state_dir, "foreign velvet");

    // 2. Real hub on a temp socket; XDG_STATE_HOME redirects the store
    //    root for BOTH the hub scan and any children it spawns.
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
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "hub socket never appeared"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut attach = AttachChild::spawn(&socket);
    attach.request(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}"#,
    );

    // 3. The foreign row: archived, titled from the transcript, no hub
    //    state (nothing hub-managed backs it).
    let sessions = list_sessions(&mut attach, 2);
    let foreign = sessions
        .iter()
        .find(|s| s["id"] == serde_json::json!(foreign_id))
        .expect("foreign transcript must be listed");
    assert_eq!(foreign["archived"], true, "{foreign}");
    assert_eq!(foreign["title"], "foreign velvet", "{foreign}");
    assert_eq!(foreign["state"], serde_json::Value::Null, "{foreign}");
    assert_eq!(foreign["store_id"], foreign_id, "{foreign}");
    assert_eq!(foreign["cwd"], "/foreign/proj", "{foreign}");

    // 4. A hub session: live, hub_id set, NOT archived. The foreign row
    //    is unchanged by the merge.
    let reply = attach
        .request(r#"{"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":"/tmp/proj"}}"#);
    assert!(reply.get("error").is_none(), "session/new failed: {reply}");
    let hub_session = reply["result"]["sessionId"].as_str().expect("sessionId");

    let sessions = list_sessions(&mut attach, 4);
    let live = sessions
        .iter()
        .find(|s| s["id"] == serde_json::json!(hub_session))
        .expect("hub session must be listed");
    assert_eq!(live["state"], "live", "{live}");
    assert_eq!(live["hub_id"], hub_session, "{live}");
    assert_eq!(live["archived"], false, "{live}");
    let foreign = sessions
        .iter()
        .find(|s| s["id"] == serde_json::json!(foreign_id))
        .expect("foreign row survives the merge");
    assert_eq!(foreign["archived"], true, "{foreign}");
    assert_eq!(foreign["state"], serde_json::Value::Null, "{foreign}");

    // Shut the hub down cleanly — and take its spawned agent children
    // with it: the hub does NOT kill children on SIGTERM (a real crash
    // leaves them orphaned too), and a stray stub holds nothing here,
    // but leaving processes behind after a test run is litter that can
    // lock transcripts other suites then read. Same /proc group-kill
    // pattern as restore.rs.
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let entries = std::fs::read_dir("/proc").unwrap();
    for entry in entries.flatten() {
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(open) = stat.find('(') else { continue };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let Ok(child) = stat[..open].trim().parse::<u32>() else {
            continue;
        };
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        if fields.len() >= 2 && fields[1] == hub.id().to_string() {
            // The spawner makes agents group leaders: kill the GROUP.
            unsafe { kill(-(child as i32), 9) };
        }
    }
    unsafe {
        kill(hub.id() as i32, 15);
    }
    let _ = hub.wait();
}
