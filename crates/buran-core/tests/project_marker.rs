//! Project identity marker (ADR 0020): `.agents/project-id` in the
//! project root; `resolve` walks up ancestors, creation lands in cwd.

use std::path::Path;

/// The walk-up in `resolve` is unbounded, so ambient markers in real
/// ancestors of the OS temp dir (e.g. `/tmp/.agents` — other buran test
/// suites start sessions with `temp_dir` as cwd and create one) would
/// leak into these assertions. Clear any marker at or above `dir`'s
/// ancestors before pinning behavior. Only the `project-id` FILE is
/// removed — never a directory: TMPDIR can live under $HOME, and an
/// ancestor there is the user's real `~/.agents` (skills live in it).
/// Removing the file is enough for hermeticity; a stray empty `.agents/`
/// directory is harmless.
fn clear_ambient_markers(dir: &Path) {
    let mut cur = dir.to_path_buf();
    while let Some(parent) = cur.parent().map(std::path::Path::to_path_buf) {
        let _ = std::fs::remove_file(parent.join(".agents/project-id"));
        cur = parent;
    }
}

#[test]
fn creates_marker_once_and_reuses_it() {
    let dir = tempfile::tempdir().unwrap();
    clear_ambient_markers(dir.path());
    let cwd = dir.path();
    let first = buran_core::project::resolve_or_create(cwd).unwrap();
    let second = buran_core::project::resolve_or_create(cwd).unwrap();
    assert_eq!(first, second);
    assert!(cwd.join(".agents/project-id").is_file());
}

#[test]
fn resolve_returns_none_for_invalid_marker_content() {
    let dir = tempfile::tempdir().unwrap();
    clear_ambient_markers(dir.path());
    std::fs::create_dir_all(dir.path().join(".agents")).unwrap();
    std::fs::write(dir.path().join(".agents/project-id"), "not-a-uuid").unwrap();
    // Invalid content -> None (the walk continues; no valid marker
    // anywhere above), no error, no overwrite.
    assert_eq!(buran_core::project::resolve(dir.path()), None);
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".agents/project-id")).unwrap(),
        "not-a-uuid"
    );
}

#[test]
fn resolve_from_subdirectory_finds_ancestor_marker() {
    let dir = tempfile::tempdir().unwrap();
    clear_ambient_markers(dir.path());
    std::fs::create_dir_all(dir.path().join("a/b/c")).unwrap();
    // Created in the cwd itself (never in an ancestor).
    let id = buran_core::project::resolve_or_create(&dir.path().join("a/b/c")).unwrap();
    assert!(dir.path().join("a/b/c/.agents/project-id").is_file());
    // A session started in a deeper subdirectory reads the ancestor's
    // marker; above the marker there is none.
    assert_eq!(
        buran_core::project::resolve(&dir.path().join("a/b/c")),
        Some(id)
    );
    assert_eq!(
        buran_core::project::resolve(&dir.path().join("a/b/c/d/e")),
        Some(id)
    );
    assert_eq!(buran_core::project::resolve(dir.path()), None);
}

#[test]
fn nearest_marker_wins_over_ancestor() {
    let dir = tempfile::tempdir().unwrap();
    clear_ambient_markers(dir.path());
    std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
    std::fs::create_dir_all(dir.path().join("a/.agents")).unwrap();
    let outer = uuid::Uuid::now_v7();
    std::fs::write(
        dir.path().join("a/.agents/project-id"),
        format!("{outer}\n"),
    )
    .unwrap();
    // No marker at a/b and below — the walk-up finds the ancestor's.
    assert_eq!(
        buran_core::project::resolve(&dir.path().join("a/b")),
        Some(outer)
    );
}

#[test]
fn invalid_marker_content_is_skipped_walk_continues() {
    let dir = tempfile::tempdir().unwrap();
    clear_ambient_markers(dir.path());
    std::fs::create_dir_all(dir.path().join("a/.agents")).unwrap();
    let inner = uuid::Uuid::now_v7();
    std::fs::write(
        dir.path().join("a/.agents/project-id"),
        format!("{inner}\n"),
    )
    .unwrap();
    // A broken marker in between does not stop the walk: an invalid one
    // at the start directory is skipped, the valid ancestor is found.
    let broken = dir.path().join("a/b/.agents");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("project-id"), "garbage").unwrap();
    assert_eq!(
        buran_core::project::resolve(&dir.path().join("a/b")),
        Some(inner)
    );
}
