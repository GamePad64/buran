//! Advisory write-lock on transcript files (ADR 0020): a second write
//! open while a writer holds the lock fails with `StoreError::Locked`;
//! readers (`list`, `head`) are unaffected.

use std::io::BufRead as _;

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

/// Production ordering of the subagent stamp (final-fix C1): the hub
/// spawns the child FIRST, then stamps — and by stamp time the child's
/// transcript writer holds the advisory write lock (an `flock` is
/// cross-process; an in-process handle would not model the real
/// contender). Two layers are pinned here:
///
/// 1. PRIMARY (the v1 fix): the child is born with `--subagent-of` and
///    writes its own head marker at `session/new`, BEFORE its writer
///    ever contends — modeled by stamping while no one holds the lock,
///    which must succeed trivially.
/// 2. FALLBACK (the hub's post-handshake rewrite, for a foreign/old
///    child that did not stamp at birth): the contender holds the lock
///    only between its own appends, so a bounded retry (~2.5 s) wins the
///    gap. A holder that never releases within the window still fails
///    `Locked` — loudly, best-effort — never hangs.
#[test]
fn stamp_lands_at_birth_before_the_child_writer_starts() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("sessions"));
    let f = store.create(head("/x")).unwrap();
    let id = f.id().to_string();
    drop(f);
    // The birth-time mark: no contender yet (the child's writer task
    // starts after `session/new`, which the head write IS part of).
    store.set_subagent_parent(&id, "parent-hub-id").unwrap();
    assert_eq!(
        store.head(&id).unwrap().subagent_of.as_deref(),
        Some("parent-hub-id")
    );
    // Idempotent re-stamp with the same parent is a no-op Ok.
    store.set_subagent_parent(&id, "parent-hub-id").unwrap();
}

#[test]
fn stamp_fallback_wins_the_gap_when_the_holder_releases() {
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("sessions"));
    let f = store.create(head("/x")).unwrap();
    let id = f.id().to_string();
    let path = f.path().to_path_buf();
    drop(f);

    // A contender modeling a real child writer: takes the flock, holds
    // it for ~1 s (between-appends scale), releases, exits. The stamp's
    // 5 x 500 ms retry window must absorb this.
    let mut child = Command::new("python3")
        .arg("-c")
        .arg(format!(
            r#"
import fcntl, sys, time
f = open({path:?}, "r+")
fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
print("locked", flush=True)
time.sleep(1)
"#,
            path = path.display().to_string(),
        ))
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn lock-holder child");
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "locked", "child must hold the lock first");

    // The fallback stamp runs UNDER the contention and must still land.
    store.set_subagent_parent(&id, "parent-hub-id").unwrap();
    assert_eq!(
        store.head(&id).unwrap().subagent_of.as_deref(),
        Some("parent-hub-id")
    );

    // No graceful shutdown: SIGKILL is the cleanup.
    let _ = child.kill();
    child.wait().unwrap();
}

#[test]
fn stamp_against_a_permanent_holder_fails_loudly_not_hangs() {
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("sessions"));
    let f = store.create(head("/x")).unwrap();
    let id = f.id().to_string();
    let path = f.path().to_path_buf();
    drop(f);

    let mut child = Command::new("python3")
        .arg("-c")
        .arg(format!(
            r#"
import fcntl, time
f = open({path:?}, "r+")
fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
print("locked", flush=True)
time.sleep(30)
"#,
            path = path.display().to_string(),
        ))
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn lock-holder child");
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "locked");

    let err = match store.set_subagent_parent(&id, "parent") {
        Err(e) => e,
        Ok(()) => panic!("expected Locked against a permanent holder"),
    };
    assert!(matches!(err, StoreError::Locked { .. }), "{err:?}");
    let _ = child.kill();
    child.wait().unwrap();
}
