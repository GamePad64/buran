//! CLI surface: `buran sessions list|rm` drive the real Store through
//! `Store::default_root()`, which reads `$HOME`. The test overrides HOME
//! for the child binary — the same env-isolation pattern as the
//! `serve_child_stdout_purity` test (acp_integration.rs), which already
//! spawns `env!("CARGO_BIN_EXE_buran-agent")`.

use std::process::{Command, Stdio};

fn run_buran_with_home(home: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_buran-agent"))
        .args(args)
        .env("HOME", home)
        .stdin(Stdio::null())
        .output()
        .expect("run buran");
    assert!(
        out.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Seeds a session whose first user message is a title, plus a second,
/// older session so list order is observable. Returns the NEWER id.
fn seed_two_sessions(home: &std::path::Path) -> (&'static str, &'static str) {
    let store_root = home.join(".local/state/buran/sessions");
    std::fs::create_dir_all(&store_root).unwrap();
    let write = |id: &str, cwd: &str, ask: &str| {
        std::fs::write(
            store_root.join(format!("{id}.atif-e.jsonl")),
            format!(
                "{}\n{}\n{}\n",
                serde_json::json!({
                    "type": "meta",
                    "meta": {"schema_version": "ATIF-v2.0", "document_type": "events"}
                }),
                serde_json::json!({
                    "type": "event", "event": {
                        "event_id": "head", "timestamp": "2026-11-12T00:00:00Z",
                        "trajectory": {
                            "status": "running",
                            "agent": {"name": "buran",
                                "model": {"name": "seed-model", "provider": "seed-provider"}},
                            "environments": [{"cwd": cwd}]
                        }
                    }
                }),
                serde_json::json!({
                    "type": "event", "event": {
                        "event_id": "u1", "timestamp": "2026-11-12T00:00:01Z",
                        "step": {"source": "user", "content": [{"type": "text", "text": ask}]}}
                }),
            ),
        )
        .unwrap();
    };
    // UUIDv7: the larger stem is the newer session.
    write(
        "01940000-0000-7000-8000-000000000001",
        "/old",
        "older question",
    );
    write(
        "01940000-0000-7000-8000-000000000002",
        "/new",
        "newer question",
    );
    (
        "01940000-0000-7000-8000-000000000002",
        "01940000-0000-7000-8000-000000000001",
    )
}

fn seed_session(home: &std::path::Path) -> &'static str {
    let store_root = home.join(".local/state/buran/sessions");
    std::fs::create_dir_all(&store_root).unwrap();
    std::fs::write(
        store_root.join("01940000-0000-7000-8000-000000000001.atif-e.jsonl"),
        format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "meta",
                "meta": {"schema_version": "ATIF-v2.0", "document_type": "events"}
            }),
            serde_json::json!({
                "type": "event", "event": {
                    "event_id": "head", "timestamp": "2026-11-12T00:00:00Z",
                    "trajectory": {
                        "status": "running",
                        "agent": {"name": "buran",
                            "model": {"name": "seed-model", "provider": "seed-provider"}},
                        "environments": [{"cwd": "/w"}]
                    }
                }
            }),
        ),
    )
    .unwrap();
    "01940000-0000-7000-8000-000000000001"
}

#[test]
fn sessions_list_and_rm_roundtrip_through_the_real_binary() {
    let home = tempfile::tempdir().unwrap();
    let id = seed_session(home.path());

    let out = run_buran_with_home(home.path(), &["sessions", "list"]);
    assert!(out.contains(id), "{out}");
    assert!(
        out.contains("2026-11-12T00:00:00Z"),
        "list carries started_at: {out}"
    );
    // The model column left the list (title + cwd replaced it); what
    // remains of the head that this roundtrip must still prove is the
    // timestamp and the id, asserted above.

    run_buran_with_home(home.path(), &["sessions", "rm", id]);
    let out = run_buran_with_home(home.path(), &["sessions", "list"]);
    assert!(!out.contains(id), "session gone after rm: {out}");
}

#[test]
fn sessions_list_shows_titles_newest_first() {
    let home = tempfile::tempdir().unwrap();
    let (newer, older) = seed_two_sessions(home.path());
    let out = run_buran_with_home(home.path(), &["sessions", "list"]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(
        lines[0].starts_with(newer) && lines[0].contains("newer question"),
        "newest session first, carrying its title: {out}"
    );
    assert!(
        lines[1].starts_with(older) && lines[1].contains("older question"),
        "older session second: {out}"
    );
    assert!(lines[0].contains("/new"), "cwd stays visible: {out}");
}

#[test]
fn sessions_list_on_empty_store_says_so() {
    let home = tempfile::tempdir().unwrap();
    let out = run_buran_with_home(home.path(), &["sessions", "list"]);
    assert!(out.to_lowercase().contains("no stored sessions"), "{out}");
}

#[test]
fn sessions_rm_unknown_id_fails_with_hint() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_buran-agent"))
        .args(["sessions", "rm", "01940000-0000-7000-8000-000000000009"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("buran sessions list"),
        "must hint the list command: {err}"
    );
}

#[test]
fn serve_fork_creates_the_branch_file_then_serves() {
    // --fork copies the transcript to a new uuidv7 file, validates it, and
    // proceeds into serve. With Stdio::null() stdin, serve exits on EOF;
    // the observable contract: a fork file appears while it runs, its head
    // carries the lineage, the original keeps exactly one line.
    let home = tempfile::tempdir().unwrap();
    let id = seed_session(home.path());

    let mut child = Command::new(env!("CARGO_BIN_EXE_buran-agent"))
        .args(["serve", "--fork", id])
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let fork_file = loop {
        let mut found = None;
        if let Ok(entries) = std::fs::read_dir(home.path().join(".local/state/buran/sessions")) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.ends_with(".jsonl") && !name.starts_with(id) {
                    found = Some(name);
                }
            }
        }
        if let Some(name) = found {
            break name;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("fork file never appeared");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };

    // Forked head carries lineage to the original.
    let text = std::fs::read_to_string(
        home.path()
            .join(".local/state/buran/sessions")
            .join(&fork_file),
    )
    .unwrap();
    assert!(
        text.contains(id),
        "fork head must record parent trajectory={id}: {text}"
    );

    // A fork is "the same conversation, new branch": the fork head patch
    // (line 2) carries the SOURCE's model, provider, and cwd (Finding 2,
    // final review). Line 1 is the ATIF meta header.
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() >= 2, "meta + head patch: {text}");
    let head_patch: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    let trajectory = &head_patch["event"]["trajectory"];
    assert_eq!(
        trajectory["agent"]["model"]["name"], "seed-model",
        "fork head must copy source model: {{lines[1]}}"
    );
    assert_eq!(
        trajectory["agent"]["model"]["provider"], "seed-provider",
        "fork head must copy source provider: {{lines[1]}}"
    );
    assert_eq!(
        trajectory["environments"][0]["cwd"], "/w",
        "fork head must copy source cwd: {{lines[1]}}"
    );
    assert_eq!(
        trajectory["parent_reason"], "fork",
        "fork lineage reason: {{lines[1]}}"
    );

    // Original untouched.
    let original = std::fs::read_to_string(
        home.path()
            .join(".local/state/buran/sessions")
            .join(format!("{id}.atif-e.jsonl")),
    )
    .unwrap();
    assert_eq!(
        original.lines().count(),
        2,
        "original keeps exactly its ATIF head (meta + trajectory patch)"
    );

    // serve exits on stdin EOF (Stdio::null); wait for it.
    let _ = child.wait();
}

#[test]
fn serve_resume_unknown_id_fails_fast() {
    // serve --resume with a garbage id must exit with an error naming the
    // list command — before speaking ACP on stdout.
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_buran-agent"))
        .args(["serve", "--resume", "01940000-0000-7000-8000-000000000009"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("buran sessions list"), "must hint: {err}");
    assert!(
        out.stdout.is_empty(),
        "stdout is the ACP channel; failures happen before it: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn sessions_list_marks_subagent_transcripts() {
    let home = tempfile::tempdir().unwrap();
    let store_root = home.path().join(".local/state/buran/sessions");
    std::fs::create_dir_all(&store_root).unwrap();
    std::fs::write(
        store_root.join("01940000-0000-7000-8000-000000000005.atif-e.jsonl"),
        format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "meta",
                "meta": {"schema_version": "ATIF-v2.0", "document_type": "events"}
            }),
            serde_json::json!({
                "type": "event", "event": {
                    "event_id": "head", "timestamp": "2026-11-18T00:00:00Z",
                    "trajectory": {
                        "status": "running",
                        "parent_trajectory_id": "01940000-0000-7000-8000-000000000001",
                        "parent_reason": "subagent",
                        "agent": {"name": "buran", "model": {"name": "m", "provider": "p"}},
                        "environments": [{"cwd": "/w"}]
                    }
                }
            }),
        ),
    )
    .unwrap();
    let out = run_buran_with_home(home.path(), &["sessions", "list"]);
    assert!(out.contains("[subagent]"), "child rows are marked: {out}");
}
