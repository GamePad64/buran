//! Lifecycle: chronological listing, fork isolation + lineage, latest,
//! remove. Fork MUST never modify the original (spec Review Focus #3).

use buran_core::atif::AtifRecord;
use buran_core::llm::ChatMessage;
use buran_core::store::{SessionHead, Store};

fn meta(cwd: &str) -> SessionHead {
    SessionHead {
        model: "m".into(),
        provider: "p".into(),
        started_at: "2026-11-12T00:00:00Z".parse().unwrap(),
        cwd: cwd.into(),
        forked_from: None,
        subagent_of: None,
        project_id: None,
    }
}

fn bytes_of(dir: &tempfile::TempDir, id: &str) -> Vec<u8> {
    std::fs::read(dir.path().join(format!("{id}.atif-e.jsonl"))).unwrap()
}

fn user_event(session: &str, text: &str) -> AtifRecord {
    buran_core::atif::emit::message_event(session, &ChatMessage::user(text))
}

#[test]
fn list_is_chronological_and_carries_head_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let a = store.create(meta("/a")).unwrap();
    let b = store.create(meta("/b")).unwrap();

    let infos = store.list().unwrap();
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[0].id, a.id(), "uuidv7 creation order == sort order");
    assert_eq!(infos[1].id, b.id());
    assert_eq!(infos[0].meta.cwd, std::path::Path::new("/a"));
}

#[test]
fn fork_copies_records_never_touches_the_original_and_records_lineage() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let mut orig = store.create(meta("/proj")).unwrap();
    orig.append(&user_event(orig.id(), "q")).unwrap();
    orig.append(&user_event(orig.id(), "a")).unwrap();

    let original_bytes = bytes_of(&dir, orig.id());

    let mut fork = store.fork(orig.id(), meta("/proj")).unwrap();
    fork.append(&user_event(fork.id(), "branch q")).unwrap();

    // Original byte-identical after fork + fork-file appends.
    assert_eq!(
        original_bytes,
        bytes_of(&dir, orig.id()),
        "original untouched"
    );

    // The write lock is per open-file-description: drop the handles
    // before the reader-side opens below.
    let fork_id = fork.id().to_string();
    let orig_id = orig.id().to_string();
    drop(fork);
    drop(orig);

    let (_, fork_records) = store.open(&fork_id).unwrap();
    assert_eq!(fork_records.len(), 5, "meta + fork head + q + a + branch q");
    let head = store.head(&fork_id).unwrap();
    assert_eq!(
        head.forked_from.as_deref(),
        Some(orig_id.as_str()),
        "lineage recorded"
    );

    let (_, orig_records) = store.open(&orig_id).unwrap();
    assert_eq!(orig_records.len(), 4, "original replay unchanged");
}

#[test]
fn latest_is_the_max_uuidv7_filename() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    assert!(store.latest().unwrap().is_none(), "empty store");
    let first = store.create(meta("/")).unwrap();
    let second = store.create(meta("/")).unwrap();
    assert_eq!(store.latest().unwrap().as_deref(), Some(second.id()));
    let _ = first;
}

#[test]
fn remove_deletes_the_file_and_notfound_on_repeat() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let f = store.create(meta("/")).unwrap();
    store.remove(f.id()).unwrap();
    assert!(matches!(store.remove(f.id()),
        Err(buran_core::store::StoreError::NotFound(id)) if id == f.id()));
}

#[test]
fn head_reads_the_source_meta_without_touching_the_file() {
    // The pre-flight read for --fork: one head_meta line-read, no open()
    // (which would truncate a torn source tail — fork repairs nothing).
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let mut orig = store.create(meta("/proj")).unwrap();
    let original_bytes = bytes_of(&dir, orig.id());
    orig.append(&user_event(orig.id(), "q")).unwrap();

    let head = store.head(orig.id()).unwrap();
    assert_eq!(head.model, "m");
    assert_eq!(head.provider, "p");
    assert_eq!(head.cwd, std::path::Path::new("/proj"));

    // A torn final line on top of the appended body must not be repaired
    // by a head() read: the file keeps every byte it had.
    let path = dir.path().join(format!("{}.atif-e.jsonl", orig.id()));
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    write!(file, "{{\"torn\"").unwrap();
    drop(file);
    let before = std::fs::read(&path).unwrap();
    let _ = store.head(orig.id()).unwrap();
    assert_eq!(before, std::fs::read(&path).unwrap(), "head() never writes");

    assert!(
        matches!(
            store.head("01940000-0000-7000-8000-000000000009"),
            Err(buran_core::store::StoreError::NotFound(_))
        ),
        "unknown id is NotFound"
    );
    let _ = original_bytes;
}

#[test]
fn fork_of_a_corrupt_source_leaves_no_orphan_session_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let mut orig = store.create(meta("/")).unwrap();
    orig.append(&user_event(orig.id(), "keep")).unwrap();
    // Corrupt line followed by a valid one — fatal mid-file corruption
    // for replay (a torn tail alone would be tolerated instead).
    use std::io::Write;
    let path = dir.path().join(format!("{}.atif-e.jsonl", orig.id()));
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(file, r#"{{"nonsense":true}}"#).unwrap();
    writeln!(
        file,
        "{}",
        serde_json::to_string(&user_event(orig.id(), "after")).unwrap()
    )
    .unwrap();
    drop(file);

    assert!(
        store.fork(orig.id(), meta("/")).is_err(),
        "corrupt source refused"
    );
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "no orphan fork file — replay must run before create"
    );
}
