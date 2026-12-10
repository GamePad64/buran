//! Reconstructing file diffs for tool calls whose execution goes through
//! external MCP servers.
//!
//! The harness owns no built-in file tools, so the old/new file contents are
//! not known to any tool result — they are *reconstructed* by snapshotting
//! candidate files before a call and comparing after (the approach built-in
//! harnesses get for free, sourced differently; see the 2026-12-10 design
//! discussion). Everything here fails open: a snapshot miss simply means no
//! diff for that call, never an error surfaced to the turn.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Maximum file size we are willing to snapshot, bytes. Larger files get no
/// diff rather than a multi-megabyte `old_text` shipped to the client.
pub(crate) const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024;

/// Argument keys that commonly carry a file path (ACT filesystem components
/// and the reference MCP fs server both use these; `source`/`destination`
/// cover `move`/`copy`-style tools).
const PATH_KEYS: &[&str] = &[
    "path",
    "file_path",
    "filepath",
    "file",
    "filename",
    "target",
    "source",
    "destination",
];

/// One candidate file's before/after contents.
///
/// `before` is `None` for a file that did not exist pre-call (new-file diff).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: PathBuf,
    pub before: Option<String>,
    pub after: String,
}

/// Extracts file paths worth snapshotting from tool-call arguments.
///
/// Two passes, tuned for recall over precision (a false candidate costs one
/// read, a missed candidate costs a lost diff):
/// 1. values of well-known path-named keys;
/// 2. any string value that looks like a path (absolute, or exists under
///    `cwd` after joining — relative paths are the common model spelling).
///
/// Deduplicated; the caller resolves relative paths against the session cwd
/// before this function sees them.
pub(crate) fn candidate_paths(args: &serde_json::Value, cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_candidates(args, cwd, &mut out);
    out.sort();
    out.dedup();
    out
}

fn collect_candidates(args: &serde_json::Value, cwd: &Path, out: &mut Vec<PathBuf>) {
    match args {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                let named = PATH_KEYS.contains(&key.as_str());
                collect_value(value, cwd, named, out);
            }
        }
        other => collect_value(other, cwd, false, out),
    }
}

fn collect_value(value: &serde_json::Value, cwd: &Path, named: bool, out: &mut Vec<PathBuf>) {
    match value {
        serde_json::Value::String(s) => {
            if !looks_like_path(s, cwd) && !(named && !s.is_empty()) {
                return;
            }
            let p = resolve(s, cwd);
            out.push(p);
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_value(item, cwd, named, out);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                let named = PATH_KEYS.contains(&key.as_str());
                collect_value(value, cwd, named, out);
            }
        }
        _ => {}
    }
}

/// Resolves a candidate path string: absolute as-is, otherwise against `cwd`.
fn resolve(s: &str, cwd: &Path) -> PathBuf {
    if is_absolute_like_str(s) {
        PathBuf::from(s)
    } else {
        cwd.join(s)
    }
}

/// Absolute-path test that works for both path grammars regardless of the
/// host OS: drive-letter (`C:\`, `C:/`), UNC (`\\server\share`), and
/// rooted Unix paths. `std::path` cannot do this on a Unix host — backslash
/// is not a separator there — so the Windows grammar is matched as a string.
fn is_absolute_like_str(s: &str) -> bool {
    let bytes = s.as_bytes();
    // UNC: \\server\share (or //server/share)
    if s.starts_with("\\\\") || s.starts_with("//") {
        return true;
    }
    // Drive letter: X:\ or X:/ (single ASCII letter + colon + separator)
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    let p = Path::new(s);
    p.is_absolute() || p.has_root()
}

/// A string looks like a path if it is absolute-like in either grammar, or
/// exists on disk once joined with `cwd` (the dominant case: relative paths
/// from the model).
fn looks_like_path(s: &str, cwd: &Path) -> bool {
    if is_absolute_like_str(s) {
        return true;
    }
    s.contains('/') || s.contains('\\') || cwd.join(s).exists()
}

/// Snapshots all candidate files (text, within the size cap). Missing files
/// and read failures record `None` — a nonexistent file is the legitimate
/// "new file" case, any other read error is fail-open (no diff later).
pub(crate) async fn snapshot(paths: &[PathBuf]) -> BTreeMap<PathBuf, Option<String>> {
    let mut out = BTreeMap::new();
    for path in paths {
        out.insert(path.clone(), read_text(path).await);
    }
    out
}

/// Re-reads a snapshotted path after the call and, if the text content
/// changed, produces a [`FileDiff`].
pub(crate) async fn diff_for(path: &Path, before: Option<&String>) -> Option<FileDiff> {
    let after = read_text(path).await?;
    if before.map(String::as_str) == Some(after.as_str()) {
        return None;
    }
    Some(FileDiff {
        path: path.to_path_buf(),
        before: before.cloned(),
        after,
    })
}

/// Text read with the size cap; any failure yields `None` (fail-open).
async fn read_text(path: &Path) -> Option<String> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    if !meta.is_file() || meta.len() > MAX_SNAPSHOT_BYTES {
        return None;
    }
    tokio::fs::read_to_string(path).await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn named_path_keys_are_candidates() {
        let args = json!({"path": "/tmp/a.rs", "content": "x"});
        let got = candidate_paths(&args, Path::new("/work"));
        assert_eq!(got, vec![PathBuf::from("/tmp/a.rs")]);
    }

    #[test]
    fn move_source_and_destination_are_candidates() {
        let args = json!({"source": "/tmp/a.rs", "destination": "/tmp/b.rs"});
        let got = candidate_paths(&args, Path::new("/work"));
        assert_eq!(
            got,
            vec![PathBuf::from("/tmp/a.rs"), PathBuf::from("/tmp/b.rs")]
        );
    }

    #[test]
    fn relative_paths_resolve_against_cwd() {
        let args = json!({"path": "src/main.rs"});
        let got = candidate_paths(&args, Path::new("/work"));
        assert_eq!(got, vec![PathBuf::from("/work/src/main.rs")]);
    }

    #[test]
    fn windows_absolute_paths_are_taken_as_is() {
        let args = json!({"path": "C:\\repo\\src\\main.rs"});
        let got = candidate_paths(&args, Path::new("C:\\repo"));
        assert_eq!(got, vec![PathBuf::from("C:\\repo\\src\\main.rs")]);
    }

    #[test]
    fn windows_unc_paths_are_taken_as_is() {
        let args = json!({"path": "\\\\server\\share\\file.txt"});
        let got = candidate_paths(&args, Path::new("C:\\repo"));
        assert_eq!(got, vec![PathBuf::from("\\\\server\\share\\file.txt")]);
    }

    #[test]
    fn array_of_paths_is_scanned() {
        let args = json!({"paths": ["/tmp/x.rs", "/tmp/y.rs"]});
        let got = candidate_paths(&args, Path::new("/work"));
        assert_eq!(
            got,
            vec![PathBuf::from("/tmp/x.rs"), PathBuf::from("/tmp/y.rs")]
        );
    }

    #[test]
    fn non_path_strings_are_ignored() {
        let args = json!({"query": "hello world", "count": 3, "flag": true});
        let got = candidate_paths(&args, Path::new("/work"));
        assert!(got.is_empty());
    }

    #[test]
    fn existing_relative_strings_without_separator_are_candidates() {
        // "README.md" exists in cwd → picked up by the exists-on-disk pass.
        let dir = std::env::temp_dir().join("buran-diff-watch-test");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("README.md"), "hi").unwrap();
        let args = json!({"path": "README.md"});
        let got = candidate_paths(&args, &dir);
        assert_eq!(got, vec![dir.join("README.md")]);
    }

    #[test]
    fn duplicates_are_deduplicated() {
        let args = json!({"path": "/tmp/a.rs", "file_path": "/tmp/a.rs"});
        let got = candidate_paths(&args, Path::new("/work"));
        assert_eq!(got, vec![PathBuf::from("/tmp/a.rs")]);
    }

    #[tokio::test]
    async fn snapshot_records_missing_file_as_none() {
        let paths = vec![PathBuf::from("/nonexistent/buran/nope.rs")];
        let snap = snapshot(&paths).await;
        assert_eq!(
            snap.get(Path::new("/nonexistent/buran/nope.rs")),
            Some(&None)
        );
    }

    #[tokio::test]
    async fn snapshot_reads_existing_file() {
        let dir = std::env::temp_dir().join("buran-diff-watch-test2");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.txt");
        std::fs::write(&p, "before").unwrap();
        let snap = snapshot(std::slice::from_ref(&p)).await;
        assert_eq!(snap.get(&p), Some(&Some("before".to_string())));
    }

    #[tokio::test]
    async fn diff_for_detects_change() {
        let dir = std::env::temp_dir().join("buran-diff-watch-test3");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("g.txt");
        std::fs::write(&p, "before").unwrap();
        let diff = diff_for(&p, Some(&"before".to_string())).await;
        assert!(diff.is_none(), "unchanged file must not produce a diff");
        std::fs::write(&p, "after").unwrap();
        let diff = diff_for(&p, Some(&"before".to_string())).await.unwrap();
        assert_eq!(diff.before.as_deref(), Some("before"));
        assert_eq!(diff.after, "after");
    }

    #[tokio::test]
    async fn diff_for_new_file_has_no_before() {
        let dir = std::env::temp_dir().join("buran-diff-watch-test4");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("new.txt");
        std::fs::write(&p, "created").unwrap();
        let diff = diff_for(&p, None).await.unwrap();
        assert_eq!(diff.before, None);
        assert_eq!(diff.after, "created");
    }
}
