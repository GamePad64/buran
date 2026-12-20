//! Store round-trip for the head's project identity (ADR 0020): the id
//! travels in the trajectory-patch extensions (`dev.buran.v1/project_id`)
//! and comes back through `head()`; legacy heads without the field
//! deserialize as `None`.

use buran_core::store::{SessionHead, Store};

fn head(project_id: Option<uuid::Uuid>) -> SessionHead {
    SessionHead {
        model: "test-model".into(),
        provider: "test".into(),
        started_at: "2026-11-12T00:00:00Z".parse().unwrap(),
        cwd: std::path::PathBuf::from("/tmp/proj"),
        forked_from: None,
        subagent_of: None,
        project_id,
    }
}

#[test]
fn project_id_round_trips_through_head() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let pid = uuid::Uuid::now_v7();
    let f = store.create(head(Some(pid))).unwrap();
    assert_eq!(store.head(f.id()).unwrap().project_id, Some(pid));
}

#[test]
fn legacy_head_without_project_id_reads_none() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let f = store.create(head(None)).unwrap();
    assert_eq!(store.head(f.id()).unwrap().project_id, None);
}
