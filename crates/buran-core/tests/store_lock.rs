//! Advisory write-lock on transcript files (ADR 0020): a second write
//! open while a writer holds the lock fails with `StoreError::Locked`;
//! readers (`list`, `head`) are unaffected.

use buran_core::session::SessionHead;
use buran_core::store::{Store, StoreError};

fn head(cwd: &str) -> SessionHead {
    SessionHead {
        model: "m".into(),
        provider: "p".into(),
        started_at: "2026-01-01T00:00:00Z".parse().unwrap(),
        cwd: cwd.into(),
        forked_from: None,
        subagent_of: None,
        project_id: None,
    }
}

#[test]
fn second_write_open_while_first_holds_lock_fails() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("sessions"));
    let f = store.create(head("/x")).unwrap();
    // `open` (write path) must now fail while `f` is alive.
    let err = match store.open(f.id()) {
        Err(e) => e,
        Ok(_) => panic!("expected Locked while the creating handle is alive"),
    };
    assert!(matches!(err, StoreError::Locked { .. }), "{err:?}");
    let id1 = f.id().to_string();
    drop(f);
    // OS releases the lock on drop; re-open succeeds.
    assert!(store.open(&id1).is_ok());
}

#[test]
fn rival_holding_the_path_lock_blocks_open() {
    // A torn final line + a lock held by an independent handle: the
    // contender must get Locked, NOT truncate the tail first. (The
    // session file's own lock is dropped first — fd-lock's flock is
    // per open file description, so a rival cannot even acquire the
    // lock while the creating handle is alive; the interesting case is
    // an unrelated holder winning the race before `open`.)
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("sessions"));
    let f = store.create(head("/x")).unwrap();
    let id = f.id().to_string();
    let path = f.path().to_path_buf();
    drop(f);
    // Simulate a torn tail so a lock-free contender would truncate.
    std::fs::write(&path, b"{torn").unwrap();
    use std::fs::OpenOptions;
    let mut rival = fd_lock::RwLock::new(OpenOptions::new().write(true).open(&path).unwrap());
    let _guard = rival.try_write().unwrap();
    let err = match store.open(&id) {
        Err(e) => e,
        Ok(_) => panic!("expected Locked"),
    };
    assert!(matches!(err, StoreError::Locked { .. }), "{err:?}");
    // The contender must not have truncated the torn tail.
    assert_eq!(std::fs::read(&path).unwrap(), b"{torn");
}

#[test]
fn readers_succeed_while_writer_holds_lock() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("sessions"));
    let f = store.create(head("/x")).unwrap();
    // The write lock must not exclude read paths.
    assert!(store.list().is_ok());
    assert!(store.head(f.id()).is_ok());
    drop(f);
}
