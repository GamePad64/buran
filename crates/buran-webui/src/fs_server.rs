//! Restricted filesystem endpoints for the webui.
//!
//! The webui acts as the hub's fs capability: browser requests are
//! canonicalized against the *session cwd* and refused (403-shaped error)
//! when the resolved path escapes it — covering `..` traversal, absolute
//! paths outside the cwd, and symlink escape (canonicalize resolves the
//! final target, and the prefix check is on the canonical prefix).

use std::path::{Path, PathBuf};

/// Why an fs request was refused.
#[derive(Debug, thiserror::Error)]
pub enum FsError {
    #[error("path escapes session cwd")]
    OutsideCwd,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unknown session: {0}")]
    UnknownSession(String),
}

/// Resolve `path` (relative or absolute) against `cwd`, refusing escapes.
///
/// Order matters:
/// 1. Lexical normalization — fold `.` and `..` components *before* any
///    filesystem access, so a multi-component non-existent tail like
///    `a/b/../../../src/lib.rs` collapses to `src/lib.rs` instead of being
///    carried verbatim into the tail of the canonical result. A `..` that
///    climbs above the root is rejected outright.
/// 2. Canonicalization — `canonicalize` the deepest *existing* ancestor
///    (plain `canonicalize` fails NotFound on non-existent paths) and
///    re-append the non-existent tail; symlinks on the existing prefix are
///    resolved here, and the non-existent tail cannot itself be a symlink.
/// 3. Prefix check — the canonical result must start with the canonical cwd.
pub fn resolve_in_cwd(cwd: &Path, path: &str) -> Result<PathBuf, FsError> {
    let joined = cwd.join(path);
    let normalized = normalize_lexically(joined)?;
    let (canonical_prefix, tail) = canonicalize_existing_prefix(normalized)?;
    let canonical = tail.into_iter().fold(canonical_prefix, |p, c| p.join(c));
    let canonical_cwd = cwd.canonicalize()?;
    if canonical.starts_with(&canonical_cwd) {
        Ok(canonical)
    } else {
        Err(FsError::OutsideCwd)
    }
}

/// Fold `.` and `..` components lexically. Returns `OutsideCwd` when a
/// `..` climbs above the path root (an unambiguous escape attempt).
fn normalize_lexically(path: PathBuf) -> Result<PathBuf, FsError> {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return Err(FsError::OutsideCwd);
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

/// Canonicalize the deepest existing ancestor of `path`; return it with the
/// list of not-yet-existing trailing components.
fn canonicalize_existing_prefix(
    mut path: PathBuf,
) -> Result<(PathBuf, Vec<std::ffi::OsString>), FsError> {
    let mut tail = Vec::new();
    loop {
        match path.canonicalize() {
            Ok(p) => return Ok((p, tail)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let last = path.file_name().ok_or(FsError::OutsideCwd)?.to_os_string();
                tail.push(last);
                if !path.pop() {
                    return Err(FsError::NotFound(path.display().to_string()));
                }
            }
            Err(e) => return Err(FsError::Io(e)),
        }
    }
}

/// Read a file inside the session cwd.
pub fn read_file(cwd: &Path, path: &str) -> Result<String, FsError> {
    let resolved = resolve_in_cwd(cwd, path)?;
    std::fs::read_to_string(&resolved).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => FsError::NotFound(path.to_string()),
        _ => FsError::Io(e),
    })
}

/// Write a file inside the session cwd (created or overwritten).
pub fn write_file(cwd: &Path, path: &str, contents: &str) -> Result<(), FsError> {
    let resolved = resolve_in_cwd(cwd, path)?;
    if let Some(parent) = resolved.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(std::fs::write(resolved, contents)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_dotdot_escape() {
        let tmp = tempfile_root();
        let proj = tmp.join("proj");
        std::fs::create_dir_all(proj.join("src")).unwrap();
        std::fs::write(proj.join("src/lib.rs"), "pub fn f() {}").unwrap();
        for path in ["/etc/passwd", "../escape", "src/../../escape"] {
            assert!(
                matches!(resolve_in_cwd(&proj, path), Err(FsError::OutsideCwd)),
                "path {path}"
            );
        }
        assert!(resolve_in_cwd(&proj, "src/lib.rs").is_ok());
    }

    #[test]
    fn multi_component_dotdot_tail_normalizes_lexically() {
        let tmp = tempfile_root();
        let proj = tmp.join("proj3");
        std::fs::create_dir_all(proj.join("src")).unwrap();
        std::fs::write(proj.join("src/lib.rs"), "ok").unwrap();
        // The reported shape (`a/b/../../../src/lib.rs`): previously the
        // non-existent tail was carried verbatim past canonicalization,
        // mangling the result (`cwd/lib.rs/src/b/a`). Lexical folding
        // resolves it properly — and here it nets one level *above* cwd,
        // so it is an escape and must be refused, not mangled.
        assert!(matches!(
            resolve_in_cwd(&proj, "a/b/../../../src/lib.rs"),
            Err(FsError::OutsideCwd)
        ));
        // The same shape that stays inside: non-existent intermediate
        // components (`a/b` don't exist) with a net in-cwd result must
        // resolve to the real file, not to a mangled tail.
        let resolved = resolve_in_cwd(&proj, "a/b/../../src/lib.rs").unwrap();
        assert_eq!(resolved, proj.join("src").join("lib.rs"));
        // A climb above the root is rejected outright, not mangled.
        assert!(matches!(
            resolve_in_cwd(&proj, "../../../../etc/passwd"),
            Err(FsError::OutsideCwd)
        ));
    }

    #[test]
    fn symlink_escape_is_refused() {
        let tmp = tempfile_root();
        let proj = tmp.join("proj2");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(tmp.join("secret.txt"), "nope").unwrap();
        std::os::unix::fs::symlink(tmp.join("secret.txt"), proj.join("link.txt")).unwrap();
        assert!(matches!(
            resolve_in_cwd(&proj, "link.txt"),
            Err(FsError::OutsideCwd)
        ));
    }

    fn tempfile_root() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("buran-webui-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
