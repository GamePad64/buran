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
/// Order matters: join with the cwd, then `canonicalize` the joined path
/// (resolving `..` and symlinks in one filesystem walk), then assert the
/// canonical result still starts with the canonical cwd. An absolute
/// out-of-cwd path fails the same way because joining an absolute path
/// replaces the base entirely, and canonicalization keeps it outside.
pub fn resolve_in_cwd(cwd: &Path, path: &str) -> Result<PathBuf, FsError> {
    let joined = cwd.join(path);
    // `canonicalize` fails on non-existent paths, so canonicalize the
    // deepest existing ancestor and re-append the remaining components.
    // This still resolves every `..` and symlink on the existing prefix,
    // which is where escapes happen; the non-existent tail cannot itself
    // be a symlink.
    let (canonical_prefix, tail) = canonicalize_existing_prefix(joined)?;
    let canonical = tail.into_iter().fold(canonical_prefix, |p, c| p.join(c));
    let canonical_cwd = cwd.canonicalize()?;
    if canonical.starts_with(&canonical_cwd) {
        Ok(canonical)
    } else {
        Err(FsError::OutsideCwd)
    }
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
