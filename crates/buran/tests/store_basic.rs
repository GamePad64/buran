//! Store contract: create/append/replay roundtrip, torn-tail tolerance,
//! append-after-torn-tail, unknown-record skip. All on tempfile (dev-dep).
//! ATIF v2.0 events documents (ADR 0014).

use buran_core::atif::{AtifRecord, Source, Step, TrajectoryEvent};
use buran_core::llm::ChatMessage;
use buran_core::store::{SessionHead, Store};

fn head() -> SessionHead {
    SessionHead {
        model: "test-model".into(),
        provider: "test".into(),
        started_at: "2026-11-12T00:00:00Z".parse().unwrap(),
        cwd: std::path::PathBuf::from("/tmp/proj"),
        forked_from: None,
        subagent_of: None,
        project_id: None,
    }
}

fn user_event(session: &str, text: &str) -> AtifRecord {
    buran_core::atif::emit::message_event(session, &ChatMessage::user(text))
}

fn step_text(record: &AtifRecord) -> Option<String> {
    let AtifRecord::Event { event, .. } = record else {
        return None;
    };
    event
        .step
        .as_ref()
        .map(|s| buran_core::atif::fold::step_text(s))
        .filter(|t| !t.is_empty())
}

#[test]
fn create_then_append_then_replay_roundtrips_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let mut f = store.create(head()).unwrap();
    let id = f.id().to_string();

    f.append(&user_event(&id, "hi")).unwrap();
    f.append(&user_event(&id, "hello")).unwrap();
    // The write lock is per open-file-description: the reader-side
    // `open` below cannot take it while this handle lives.
    drop(f);

    let (_, records) = store.open(&id).unwrap();
    assert_eq!(records.len(), 4, "meta + head patch + 2 step events");
    assert!(matches!(&records[0], AtifRecord::Meta { .. }));
    // Head patch: line 2 is a trajectory event.
    assert!(matches!(&records[1], AtifRecord::Event { event, .. } if event.trajectory.is_some()));
    assert_eq!(step_text(&records[2]).as_deref(), Some("hi"));
    assert_eq!(step_text(&records[3]).as_deref(), Some("hello"));
}

#[test]
fn torn_final_line_is_a_warning_and_replay_stops_at_last_good_line() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let mut f = store.create(head()).unwrap();
    let id = f.id().to_string();
    f.append(&user_event(&id, "full")).unwrap();

    // Simulate a crash mid-append: truncate the file mid-line.
    let path = dir.path().join(format!("{id}.atif-e.jsonl"));
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, &bytes[..bytes.len() - 4]).unwrap(); // cut into last record
    drop(f); // release the write lock before the reader-side open

    let (_, records) = store.open(&id).unwrap();
    assert_eq!(records.len(), 2, "meta + head only — torn line dropped");
}

#[test]
fn append_after_torn_tail_produces_a_valid_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let mut f = store.create(head()).unwrap();
    let id = f.id().to_string();
    f.append(&user_event(&id, "one")).unwrap();

    let path = dir.path().join(format!("{id}.atif-e.jsonl"));
    std::fs::write(&path, {
        let mut b = std::fs::read(&path).unwrap();
        b.extend_from_slice(b"{\"type\":\"eve"); // torn tail, no newline
        b
    })
    .unwrap();

    // Re-open: replay stops at the torn line; the append handle must
    // position itself at a line boundary so the next append is clean.
    drop(f); // release the write lock before the reader-side open
    let (mut f2, records) = store.open(&id).unwrap();
    assert_eq!(
        records.len(),
        3,
        "meta + head + one survive — only the torn fragment dropped"
    );
    f2.append(&user_event(&id, "two")).unwrap();
    drop(f2); // release the write lock before the reader-side open

    let (_, records) = store.open(&id).unwrap();
    assert_eq!(
        records.len(),
        4,
        "meta + head + one + two — no torn fragment remains"
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.ends_with('\n'), "file must stay newline-terminated");
}

#[test]
fn unknown_record_types_are_skipped_on_replay() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let f = store.create(head()).unwrap();
    let id = f.id().to_string();
    // Hand-write a line with an unknown `type` (forward compat, RFC 0004).
    use std::io::Write;
    let path = dir.path().join(format!("{id}.atif-e.jsonl"));
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(file, r#"{{"type":"from_the_future","x":1}}"#).unwrap();
    drop(file);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(
        file,
        "{}",
        serde_json::to_string(&user_event(&id, "after")).unwrap()
    )
    .unwrap();
    drop(file);
    drop(f); // release the write lock before the reader-side open

    let (_, records) = store.open(&id).unwrap();
    assert_eq!(records.len(), 3, "unknown line skipped, step event kept");
    assert_eq!(step_text(&records[2]).as_deref(), Some("after"));
}

#[test]
fn fork_never_touches_the_original_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let mut f = store.create(head()).unwrap();
    let id = f.id().to_string();
    f.append(&user_event(&id, "one")).unwrap();

    // A torn tail on the source must not be "repaired" by a fork —
    // the original file is never opened for writing (brief contract),
    // so its bytes survive byte-for-byte even though `open` would
    // truncate the same tail.
    let path = dir.path().join(format!("{id}.atif-e.jsonl"));
    std::fs::write(&path, {
        let mut b = std::fs::read(&path).unwrap();
        b.extend_from_slice(b"{\"type\":\"eve"); // torn tail, no newline
        b
    })
    .unwrap();
    let original = std::fs::read(&path).unwrap();

    let forked = store.fork(f.id(), head()).unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        original,
        "fork must leave the source file byte-for-byte identical"
    );
    // The fork itself got the surviving records (meta + head + "one").
    let fork_id = forked.id().to_string();
    drop(forked); // release the write lock before the reader-side open
    let (_, records) = store.open(&fork_id).unwrap();
    assert_eq!(
        records.len(),
        3,
        "fork carries meta + head + surviving body records"
    );
    assert_eq!(step_text(&records[2]).as_deref(), Some("one"));
}

#[test]
fn list_survives_a_corrupt_body_line() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let mut f = store.create(head()).unwrap();
    let id = f.id().to_string();
    f.append(&user_event(&id, "keep")).unwrap();
    // Hand-write a corrupt line into the BODY (parseable as nothing,
    // has no `type` key, not last — a hard Corrupt for `open`).
    use std::io::Write;
    let path = dir.path().join(format!("{id}.atif-e.jsonl"));
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(file, r#"{{"nonsense":true}}"#).unwrap();
    drop(file);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(
        file,
        "{}",
        serde_json::to_string(&user_event(&id, "after")).unwrap()
    )
    .unwrap();
    drop(file);

    // open() correctly refuses the file…
    assert!(
        store.open(f.id()).is_err(),
        "corrupt mid-file line is fatal for replay"
    );
    // …but the catalog still lists the session from its head lines.
    let sessions = store.list().unwrap();
    assert_eq!(
        sessions.len(),
        1,
        "corrupt body must not drop the session from list()"
    );
    assert_eq!(sessions[0].id, f.id());
    assert_eq!(sessions[0].meta.model, "test-model");
}

#[test]
fn head_patch_step_source_round_trip() {
    // Sanity for the fold helper: an agent step with actions parses back
    // with its tool call intact.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let mut f = store.create(head()).unwrap();
    let id = f.id().to_string();
    f.append(&buran_core::atif::emit::message_event(
        &id,
        &ChatMessage::assistant_with_tool_calls(vec![buran_core::llm::ToolCallReq {
            id: "call_9".into(),
            ty: buran_core::llm::FunctionType::Function,
            function: buran_core::llm::FunctionCall {
                name: "fs/read".into(),
                arguments: r#"{"path":"a"}"#.into(),
            },
        }]),
    ))
    .unwrap();
    drop(f); // release the write lock before the reader-side open
    let (_, records) = store.open(&id).unwrap();
    let AtifRecord::Event { event, .. } = &records[2] else {
        panic!()
    };
    let step = event.step.as_ref().unwrap();
    assert_eq!(step.source, Source::Agent);
    let actions = step.actions.as_ref().unwrap();
    assert_eq!(actions[0].action_id, "call_9");
    assert_eq!(actions[0].name.as_deref(), Some("fs/read"));
    // Fold: assistant tool-call message reconstructs.
    let (history, _, _) = buran_core::atif::fold::fold_history(&records);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].tool_calls.len(), 1);

    // Compile-time use of the remaining fold imports (Step, TrajectoryEvent
    // shape checks live in the lib tests).
    let _ = Step {
        step_id: None,
        source: Source::System,
        start_time: None,
        end_time: None,
        content: None,
        actions: None,
        compaction: None,
        stop_reason: None,
        error: None,
        metrics: None,
    };
    let _ = TrajectoryEvent {
        event_id: String::new(),
        timestamp: jiff::Timestamp::UNIX_EPOCH,
        response_id: None,
        branch: None,
        trajectory: None,
        step: None,
        action: None,
    };
}
