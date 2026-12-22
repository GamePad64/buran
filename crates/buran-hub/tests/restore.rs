//! Session restore (Task 9) with a real `buran serve` child.
//!
//! Flow: real hub on a temp socket → `buran-hub attach` bridge (the
//! line-delimited stdio dialect; the hub socket itself is length-framed)
//! → `session/new` (registry entry, cwd pin) → a REAL `buran serve`
//! child is started and then killed (SIGKILL on its process group — the
//! pinned real-kill requirement) → `session/load` spawns a fresh
//! `buran serve --resume <id>` child → the fresh child opens and
//! validates the stored ATIF transcript.
//!
//! Replay-to-subscriber adaptation (allowed by the brief): the hub does
//! not yet wire per-connection session subscriptions (Task 5's mux
//! subscribe path exists, the server does not attach connections to
//! sessions), so the replay fan-out is covered by the mux-level mock
//! test `load_resurrects_dead_session`; here the transcript read is
//! proven two ways through real processes: a valid transcript loads
//! (the resume handshake only completes after the child's
//! `Store::open` succeeded), and a corrupt transcript makes `load`
//! fail (the resume child dies before the ACP handshake). LLM stays
//! mocked-by-config (an unroutable URL — no real HTTP server, per
//! AGENTS.md); no prompt is sent, so no LLM round-trip happens.

use std::io::{BufRead, BufReader, Write};
#[cfg(target_os = "linux")]
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Newline-delimited JSON-RPC over a child's stdio (the attach bridge's
/// dialect).
struct Rpc {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: BufReader<std::process::ChildStdout>,
}

impl Rpc {
    fn spawn(bin: &str, args: &[&str], envs: &[(String, String)]) -> Self {
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if std::env::var("BURAN_E2E_HUB_LOG").is_ok() {
                Stdio::inherit()
            } else {
                Stdio::null()
            });
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn child");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
        }
    }

    /// Send a request and read lines until its reply arrives
    /// (notifications pass through). Hangs are the test framework's
    /// problem only up to this deadline: a missing reply panics here.
    fn request(&mut self, id: u64, line: &str) -> serde_json::Value {
        {
            let stdin = self.stdin.as_mut().expect("stdin open");
            writeln!(stdin, "{line}").expect("write");
            stdin.flush().expect("flush");
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for reply id {id}"
            );
            let mut buf = String::new();
            let n = self
                .stdout
                .read_line(&mut buf)
                .expect("read from child stdout");
            assert!(n > 0, "child closed stdout while waiting for id {id}");
            let Ok(v) = serde_json::from_str::<serde_json::Value>(buf.trim()) else {
                continue;
            };
            if v.get("method").is_none() && v.get("id").and_then(|i| i.as_u64()) == Some(id) {
                return v;
            }
        }
    }
}

impl Drop for Rpc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Agent config for the children: a mock provider (URL nothing dials —
/// no prompt is sent) in an isolated HOME. The mock-provider config
/// keeps the LLM leg out of the test per AGENTS.md (hclient-mock is
/// in-process only, and these are separate processes; an unroutable
/// URL is the honest stand-in for "no LLM call will be made").
fn agent_env(home: &std::path::Path) -> Vec<(String, String)> {
    let config = "[providers.mock]\nbase_url = \"http://127.0.0.1:1/v1\"\napi_key = \"sk-test\"\n\n[roles]\nsession = \"mock/mock-model\"\n\n[permissions]\npolicy = \"allow_all\"\n";
    // The agent reads `$HOME/.config/buran/config.toml` (XDG_CONFIG_HOME
    // is not consulted for the global config; see Config::load_with_env).
    let dir = home.join(".config/buran");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), config).unwrap();
    // The HUB spawns `buran serve` by command string: put the real
    // workspace binary on the hub child's PATH via a stub dir.
    let stub_dir = home.parent().unwrap().join("stub-bin");
    std::fs::create_dir_all(&stub_dir).unwrap();
    let stub = stub_dir.join("buran");
    std::fs::write(
        &stub,
        format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", buran_bin().display()),
    )
    .unwrap();
    // Alias for default_agent_bin's PATH-first `buran-agent` lookup — a
    // real installed buran-agent must not shadow this stub.
    std::fs::hard_link(&stub, stub_dir.join("buran-agent")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!(
        "{}:{}",
        stub_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    vec![
        ("HOME".into(), home.display().to_string()),
        ("PATH".into(), path),
    ]
}

/// Seed an ATIF-e transcript: metadata head patch (cwd pin) + one user
/// step + one agent step — the records `session/load` replays as
/// user/agent message chunks.
fn seed_transcript(home: &std::path::Path, id: &str, cwd: &std::path::Path, corrupt: bool) {
    let root = home.join(".local/state/buran/sessions");
    std::fs::create_dir_all(&root).unwrap();
    let ts = "2026-11-29T00:00:00Z";
    let mut body = String::new();
    for line in [
        // Line 1: ATIF meta header (schema pin).
        serde_json::json!({
            "type": "meta",
            "meta": {"schema_version": "ATIF-v2.0", "document_type": "events",
                     "create_time": ts}
        }),
        // Line 2: the head trajectory patch (cwd pin the resume path
        // validates against; mirrors `Store::create`).
        serde_json::json!({
            "type": "event", "sessionId": id, "trajectoryId": id,
            "event": {"eventId": "head", "timestamp": ts,
                      "trajectory": {"status": "running",
                                     "agent": {"name": "buran",
                                               "model": {"name": "mock-model",
                                                          "provider": "mock"}},
                                     "environments": [{"cwd": cwd.display().to_string()}]}}
        }),
        // Lines 3-4: one user step, one agent step — the records
        // `session/load` replays as user/agent message chunks.
        serde_json::json!({
            "type": "event", "sessionId": id, "trajectoryId": id,
            "event": {"eventId": "seed-user", "timestamp": ts,
                      "step": {"source": "user",
                               "content": [{"type": "text", "text": "remember VELVET"}]}}
        }),
        serde_json::json!({
            "type": "event", "sessionId": id, "trajectoryId": id,
            "event": {"eventId": "seed-agent", "timestamp": ts,
                      "step": {"source": "agent",
                               "content": [{"type": "text", "text": "velvet noted"}]}}
        }),
    ] {
        body.push_str(&line.to_string());
        body.push('\n');
    }
    if corrupt {
        // A bad line in the MIDDLE (not a torn tail): `Store::open`
        // treats that as fatal, so the resume child dies before its ACP
        // handshake and the hub's spawn fails loudly.
        body.insert(body.len() / 2, '\n');
        body.insert_str(body.len() / 2, "this is not json");
    }
    std::fs::write(root.join(format!("{id}.atif-e.jsonl")), body).unwrap();
}

/// Direct children of `pid`, read from /proc (Linux-only like the kill
/// below; the hub crate carries no procfs dependency).
fn hub_child_pids(pid: u32) -> Vec<u32> {
    let mut kids = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return kids;
    };
    for entry in entries.flatten() {
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // stat: "<pid> (<comm>) S <ppid> ...". The pid precedes the
        // parenthesized comm; ppid is the second field after it.
        let Some(open) = stat.find('(') else { continue };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let Ok(child) = stat[..open].trim().parse::<u32>() else {
            continue;
        };
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        if fields.len() >= 2 && fields[1] == pid.to_string() {
            kids.push(child);
        }
    }
    kids
}

/// SIGKILL the process GROUP `pid` leads (the SDK spawns agents as
/// group leaders; killing the group takes bundled-MCP children with it,
/// mirroring a real crash).
fn kill_pid_group(pid: i32) {
    // libc's kill(2) with a negative pid targets the whole process GROUP
    // (the SDK spawns agents as group leaders; killing the group takes
    // bundled-MCP children with it, mirroring a real crash). Plain libc
    // instead of inline asm: the asm! version was x86_64-only and broke
    // the aarch64-linux build (final-fix minor 1).
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe {
        kill(-pid, 9); // SIGKILL
    }
}

/// The `buran` agent binary is not a target of this crate, so
/// `CARGO_BIN_EXE_` does not carry it; it sits next to this test binary
/// in the target directory once the workspace builds it.
fn buran_bin() -> std::path::PathBuf {
    // The hub test binary sits next to the hub binary in the shared
    // target dir; the agent binary is the sibling `buran`.
    let hub_exe = env!("CARGO_BIN_EXE_buran-hub");
    let candidate = std::path::Path::new(hub_exe)
        .parent()
        .expect("hub exe parent")
        .join("buran-agent");
    assert!(
        candidate.exists(),
        "buran binary not found at {} (build the workspace first)",
        candidate.display()
    );
    candidate
}

fn new_session(client: &mut Rpc, cwd: &std::path::Path, id: u64) -> String {
    let params = serde_json::json!({ "cwd": cwd.display().to_string() });
    let reply = client.request(
        id,
        &format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"session/new","params":{params}}}"#),
    );
    assert!(reply.get("error").is_none(), "session/new failed: {reply}");
    reply["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string()
}

fn load(client: &mut Rpc, session_id: &str, id: u64) -> serde_json::Value {
    let params = serde_json::json!({ "sessionId": session_id });
    client.request(
        id,
        &format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"session/load","params":{params}}}"#),
    )
}

#[test]
#[cfg(target_os = "linux")]
fn killed_agent_child_and_load_restores_from_transcript() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let hub_home = home.path().join("hub-home");
    std::fs::create_dir_all(&hub_home).unwrap();
    let envs = agent_env(&hub_home);

    // 1. Real hub on a temp socket; everything talks through `attach`
    //    bridges (the hub socket is length-framed, the bridge stdio is
    //    line-delimited — exactly Zed's path).
    let socket = home.path().join("hub.sock");
    let hub = Rpc::spawn(
        env!("CARGO_BIN_EXE_buran-hub"),
        &["serve", "--socket", socket.to_str().unwrap()],
        &envs,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(Instant::now() < deadline, "hub socket never appeared");
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut client = Rpc::spawn(
        env!("CARGO_BIN_EXE_buran-hub"),
        &["attach", "--socket", socket.to_str().unwrap()],
        &envs,
    );

    // 2. Register the session (registry entry + cwd pin).
    let session_id = new_session(&mut client, cwd.path(), 1);

    // 3. session/new now SPAWNS the session's agent child (Task 13) —
    //    which IS the child this test kills (the hub resolved the real
    //    `buran` from the PATH we gave the hub process). Find the child
    //    pid via /proc (children of the hub pid), then a REAL kill: the
    //    process group (the SDK spawns agents as their own group
    //    leaders, so the group kill reaches bundled MCP children too).
    let agent_pids = hub_child_pids(hub.child.id());
    assert!(
        !agent_pids.is_empty(),
        "session/new must spawn an agent child (Task 13); hub pid {}, children {:?}",
        hub.child.id(),
        agent_pids
    );
    for pid in &agent_pids {
        kill_pid_group(*pid as i32);
    }

    // The death watcher (Task 13) flips the registry entry to Dead and
    // detaches the link — poll for that, it IS the kill's observable.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = client.request(
            9,
            r#"{"jsonrpc":"2.0","id":9,"method":"_buran/hubListSessions","params":null}"#,
        );
        // Catalog rows (ADR 0020): the row id is the TRANSCRIPT id once
        // the child's transcript exists, so poll by hub_id; dead state
        // serializes as the "dead: <reason>" string (was the enum shape
        // `{"Dead": ...}`).
        let dead = reply["result"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| {
                s["hub_id"] == serde_json::json!(session_id)
                    && s["state"]
                        .as_str()
                        .is_some_and(|state| state.starts_with("dead"))
            });
        if dead {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "session never flipped Dead after the agent kill"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // 4. Seed the transcript the first child would have written, then
    //    resurrect: `session/load` spawns `buran serve --resume <id>`
    //    through the real spawner. The resume child only completes its
    //    ACP handshake after `Store::open` validated the transcript, so
    //    a successful load PROVES the fresh child read the stored file.
    seed_transcript(&hub_home, &session_id, cwd.path(), false);
    let reply = load(&mut client, &session_id, 2);
    assert!(
        reply.get("error").is_none(),
        "load on the killed session must succeed: {reply}"
    );
    assert_eq!(reply["result"]["restored"], true);
    assert_eq!(reply["result"]["sessionId"], session_id);

    // 5. The registry lists the session Live again (restored, usable).
    let reply = client.request(
        3,
        r#"{"jsonrpc":"2.0","id":3,"method":"_buran/hubListSessions","params":null}"#,
    );
    let sessions = reply["result"]["sessions"].as_array().expect("sessions");
    let entry = sessions
        .iter()
        .find(|s| s["hub_id"] == serde_json::json!(session_id))
        .expect("restored session listed");
    assert_eq!(
        entry["state"], "live",
        "restored entry must be Live: {entry}"
    );

    drop(hub);
}

#[test]
#[cfg(target_os = "linux")]
fn load_on_corrupt_transcript_fails_loudly() {
    // Negative control for the positive test above: a corrupt transcript
    // (bad line mid-file, not a torn tail) kills the resume child before
    // its ACP handshake — the hub must surface a real error, not hang or
    // fake success. This is what makes the happy path's "the fresh child
    // read the transcript" claim falsifiable.
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let hub_home = home.path().join("hub-home");
    std::fs::create_dir_all(&hub_home).unwrap();
    let envs = agent_env(&hub_home);

    let socket = home.path().join("hub.sock");
    let hub = Rpc::spawn(
        env!("CARGO_BIN_EXE_buran-hub"),
        &["serve", "--socket", socket.to_str().unwrap()],
        &envs,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(Instant::now() < deadline, "hub socket never appeared");
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut client = Rpc::spawn(
        env!("CARGO_BIN_EXE_buran-hub"),
        &["attach", "--socket", socket.to_str().unwrap()],
        &envs,
    );

    let session_id = new_session(&mut client, cwd.path(), 1);
    seed_transcript(&hub_home, &session_id, cwd.path(), true);
    let reply = load(&mut client, &session_id, 2);
    assert!(
        reply.get("error").is_some(),
        "load on a corrupt transcript must fail: {reply}"
    );

    drop(hub);
}

/// Fix round 1 (Task 6 review): loading a LIVE hub child by its
/// TRANSCRIPT id must not double-spawn. The mux's already-live gate keys
/// on the load argument (hub id); the transcript id falls to the loader,
/// which must recognize the live child through the registry's store_id
/// and refuse with the mux's already-live error.
#[test]
#[cfg(target_os = "linux")]
fn load_by_live_child_transcript_id_is_rejected() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let hub_home = home.path().join("hub-home");
    std::fs::create_dir_all(&hub_home).unwrap();
    let envs = agent_env(&hub_home);

    let socket = home.path().join("hub.sock");
    let hub = Rpc::spawn(
        env!("CARGO_BIN_EXE_buran-hub"),
        &["serve", "--socket", socket.to_str().unwrap()],
        &envs,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(Instant::now() < deadline, "hub socket never appeared");
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut client = Rpc::spawn(
        env!("CARGO_BIN_EXE_buran-hub"),
        &["attach", "--socket", socket.to_str().unwrap()],
        &envs,
    );

    // A LIVE hub child: session/new spawns it and its transcript lands
    // in the store (the transcript id is stamped into the registry as
    // store_id). Wait for the file — it IS the id under test.
    let session_id = new_session(&mut client, cwd.path(), 1);
    let store_dir = hub_home.join(".local/state/buran/sessions");
    let transcript_id = loop {
        let entries = std::fs::read_dir(&store_dir)
            .expect("store dir exists once the child created its transcript")
            .filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().ends_with(".atif-e.jsonl"));
        if let Some(entry) = entries {
            break entry
                .file_name()
                .to_string_lossy()
                .trim_end_matches(".atif-e.jsonl")
                .to_string();
        }
        assert!(
            Instant::now() < deadline,
            "live child never wrote a transcript"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_ne!(transcript_id, session_id, "hub id vs ATIF id differ");

    // Load by the CHILD'S transcript id: the child is live, so this must
    // be refused with the already-live error, not spawn a second child.
    let reply = load(&mut client, &transcript_id, 2);
    let text = serde_json::to_string(&reply).unwrap();
    assert!(
        text.contains("already live"),
        "load by a live child's transcript id must be rejected: {reply}"
    );

    // Exactly ONE registry row backs the child (no stale synthesized
    // row keyed by the transcript id).
    let reply = client.request(
        3,
        r#"{"jsonrpc":"2.0","id":3,"method":"_buran/hubListSessions","params":null}"#,
    );
    let rows: Vec<&serde_json::Value> = reply["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| {
            s["hub_id"] == serde_json::json!(session_id)
                || s["hub_id"] == serde_json::json!(transcript_id)
        })
        .collect();
    assert_eq!(rows.len(), 1, "exactly one row for the child: {rows:?}");

    drop(hub);
}

/// Resurrect after a hub restart (Task 6 / ADR 0020): a transcript on
/// disk whose registry entry is GONE must still load by its ATIF id —
/// the loader synthesizes a registry entry from the store head and takes
/// the normal resurrect path. The hub is never restarted here; the
/// registry miss is produced by loading a transcript id the registry
/// has never seen (seeded directly into the store, like a session left
/// behind by a previous hub process).
#[test]
#[cfg(target_os = "linux")]
fn resurrect_from_store_scan_without_registry_entry() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let hub_home = home.path().join("hub-home");
    std::fs::create_dir_all(&hub_home).unwrap();
    let mut envs = agent_env(&hub_home);
    // Pin the store root the hub (and its children) resolve: the
    // transcript below is seeded into exactly this directory.
    let state_dir = hub_home.join(".local/state");
    envs.push(("XDG_STATE_HOME".into(), state_dir.display().to_string()));
    // `seed_transcript` lays transcripts at `<arg>/.local/state/buran/
    // sessions`, which is exactly this store root once XDG is pinned.

    let socket = home.path().join("hub.sock");
    let hub = Rpc::spawn(
        env!("CARGO_BIN_EXE_buran-hub"),
        &["serve", "--socket", socket.to_str().unwrap()],
        &envs,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(Instant::now() < deadline, "hub socket never appeared");
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut client = Rpc::spawn(
        env!("CARGO_BIN_EXE_buran-hub"),
        &["attach", "--socket", socket.to_str().unwrap()],
        &envs,
    );

    // A transcript the FRESH registry knows nothing about: one written
    // straight into the store (the schema the CURRENT buran writes),
    // like a session left behind by a previous hub process — the store
    // outlives the registry (ADR 0020).
    let transcript_id = {
        let store = buran_core::store::Store::new(state_dir.join("buran/sessions"));
        let mut file = store
            .create(buran_core::session::SessionHead {
                model: "mock-model".into(),
                provider: "mock".into(),
                started_at: buran_core::store::timestamp_now(),
                cwd: cwd.path().display().to_string().into(),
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
                        text: Some("velvet".into()),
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
    };

    // session/load with the transcript id alone must resurrect.
    let reply = load(&mut client, &transcript_id, 1);
    assert!(
        reply.get("error").is_none(),
        "load by bare transcript id must succeed: {reply}"
    );
    assert_eq!(reply["result"]["restored"], true);
    assert_eq!(reply["result"]["sessionId"], transcript_id);

    // The session is usable: a prompt reaches the fresh child. The
    // child fast-fails on the unroutable mock provider, so the reply may
    // be a turn result or a turn error — neither proves a regression.
    // The regression this test guards is the LOADER miss, which surfaces
    // as "no registry entry …".
    let params = serde_json::json!({
        "sessionId": transcript_id,
        "blocks": [{"type": "text", "text": "ping"}]
    });
    let reply = client.request(
        2,
        &format!(r#"{{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{params}}}"#),
    );
    let text = serde_json::to_string(&reply).unwrap();
    assert!(
        !text.contains("no registry entry"),
        "prompt after resurrect must not hit the registry/loader miss: {reply}"
    );

    // The synthesized entry is listed and live.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = client.request(
            3,
            r#"{"jsonrpc":"2.0","id":3,"method":"_buran/hubListSessions","params":null}"#,
        );
        let listed = reply["result"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["hub_id"] == serde_json::json!(transcript_id) && s["state"] == "live");
        if listed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "synthesized session never appeared live in the listing"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    drop(hub);
}
