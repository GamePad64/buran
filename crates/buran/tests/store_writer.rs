//! Store writer task: ordering, acks, failure surfacing, byte-identity
//! with direct `SessionFile::append` output.

use buran_core::atif::AtifRecord;
use buran_core::llm::ChatMessage;
use buran_core::store::{SessionHead, Store, WriterHandle};

fn meta() -> SessionHead {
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

fn msg(session: &str, n: usize) -> AtifRecord {
    buran_core::atif::emit::message_event(session, &ChatMessage::user(format!("m{n}")))
}

fn usage(session: &str) -> AtifRecord {
    buran_core::atif::emit::usage_event(
        session,
        &buran_core::llm::Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            total_tokens: 15,
        },
    )
}

/// 10 appends through the writer land as 10 lines, in order.
#[tokio::test]
async fn ten_appends_land_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let id = {
        let file = store.create(meta()).unwrap();
        let id = file.id().to_string();
        let writer = file.spawn_writer();
        for n in 0..10 {
            writer.append(&msg(&id, n)).expect("append queued");
        }
        drop(writer); // close the channel; the task drains and exits
        id
    };
    // Give the task a moment to drain; drop(writer) only closes the
    // channel, the final append may still be in flight.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let (_file, records) = store.open(&id).unwrap();
    assert_eq!(records.len(), 12, "meta + head + 10 messages");
    for (i, record) in records.iter().enumerate().skip(2) {
        let expected = format!("m{}", i - 2);
        let AtifRecord::Event { event, .. } = record else {
            panic!("record {i} must be an event: {record:?}");
        };
        let step = event.step.as_ref().expect("a step");
        let text = buran_core::atif::fold::step_text(step);
        assert_eq!(text, expected, "order must be preserved");
    }
}

/// `append_acked` resolves once the record is on disk.
#[tokio::test]
async fn acked_append_resolves_ok() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let writer = store.create(meta()).unwrap().spawn_writer();

    let sid = {
        let sessions = store.list().unwrap();
        assert_eq!(sessions.len(), 1);
        sessions[0].id.clone()
    };
    writer.append_acked(&msg(&sid, 1)).await.expect("acked ok");
    // The record is readable from another handle right now.
    let content = std::fs::read_to_string(dir.path().join(format!("{}.atif-e.jsonl", {
        // find the single session id by listing
        let sessions = store.list().unwrap();
        assert_eq!(sessions.len(), 1);
        sessions[0].id.clone()
    })))
    .unwrap();
    assert_eq!(content.lines().count(), 3, "meta + head + 1 acked message");
}

/// Byte-identity: the same record sequence through the writer produces a
/// transcript byte-for-byte equal to direct `SessionFile::append`.
fn regex_free_normalize(line: String) -> String {
    // Normalize "-ev-<n>" event ids: the emitter's counter is
    // process-global, so sequence-identical files in one process hold
    // different numbers. Also normalize RFC 3339 timestamps: the two
    // files are written at different real instants, and typed
    // `Timestamp` fields carry nanosecond precision. Everything else
    // must match byte-for-byte.
    let mut out = String::with_capacity(line.len());
    let mut rest = line.as_str();
    while let Some(pos) = rest.find("-ev-") {
        out.push_str(&rest[..pos + 4]);
        rest = &rest[pos + 4..];
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        rest = &rest[digits..];
    }
    // "timestamp":"<instant>" → "timestamp":"T"
    const TS_KEY: &str = "\"timestamp\":\"";
    if let Some(start) = rest.find(TS_KEY)
        && let Some(len) = rest[start + TS_KEY.len()..].find('"')
    {
        let value_end = start + TS_KEY.len() + len;
        out.push_str(&rest[..start + TS_KEY.len()]);
        out.push('T');
        rest = &rest[value_end..];
    }
    out.push_str(rest);
    out
}

#[tokio::test]
async fn writer_output_is_byte_identical_to_direct_append() {
    // Sequence-building needs the session id; both sides use their own
    // file's id — byte-identity compares structure, and the ids differ
    // between the two files, so the comparison strips the id-bearing
    // envelope lines and compares payloads directly.
    let sequence = |sid: &str, n: usize| -> Vec<AtifRecord> {
        (0..n)
            .map(|i| msg(sid, i))
            .chain(std::iter::once(usage(sid)))
            .collect()
    };

    let direct_dir = tempfile::tempdir().unwrap();
    let direct_store = Store::new(direct_dir.path());
    let mut direct = direct_store.create(meta()).unwrap();
    let direct_id = direct.id().to_string();
    for record in &sequence(&direct_id, 5) {
        direct.append(record).unwrap();
    }

    let writer_dir = tempfile::tempdir().unwrap();
    let writer_store = Store::new(writer_dir.path());
    let writer_file = writer_store.create(meta()).unwrap();
    let writer_id = writer_file.id().to_string();
    let writer: WriterHandle = writer_file.spawn_writer();
    for record in &sequence(&writer_id, 5) {
        writer.append_acked(record).await.unwrap();
    }
    drop(writer);

    // Body lines with the session id replaced: the writer must produce
    // byte-identical body content for identical records.
    let strip_ids = |bytes: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(bytes)
            .lines()
            .skip(2) // meta + head patch (id-bearing)
            .map(|l| {
                let l = l.replace(&direct_id, "SID").replace(&writer_id, "SID");
                // event ids carry a process-global counter; normalize them
                regex_free_normalize(l)
            })
            .collect()
    };
    assert_eq!(
        strip_ids(
            &std::fs::read(direct_dir.path().join(format!("{direct_id}.atif-e.jsonl"))).unwrap()
        ),
        strip_ids(
            &std::fs::read(writer_dir.path().join(format!("{writer_id}.atif-e.jsonl"))).unwrap()
        ),
        "writer output must equal direct append (id-normalized)"
    );
}
