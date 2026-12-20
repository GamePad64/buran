//! Project identity: a UUID marker inside the project
//! (`<project>/.agents/project-id`, ADR 0020). The marker travels with
//! the directory, so a moved project keeps its session history. `resolve`
//! walks up to the nearest ancestor marker; creation happens in the cwd
//! itself (no root-detection heuristics — the marker is created where the
//! session starts, and the walk-up covers the "subdirectory of the
//! project" case for reads).

use std::path::{Path, PathBuf};

use uuid::Uuid;

const MARKER: &str = ".agents/project-id";

/// Where the marker for `cwd` itself would live.
pub fn marker_path(cwd: &Path) -> PathBuf {
    cwd.join(MARKER)
}

/// Nearest project id at or above `cwd`, if any marker parses as a UUID.
/// Invalid marker content is skipped, not fatal — the walk continues to
/// the ancestors.
pub fn resolve(cwd: &Path) -> Option<Uuid> {
    let mut dir = cwd;
    loop {
        if let Ok(Ok(id)) =
            std::fs::read_to_string(marker_path(dir)).map(|t| Uuid::parse_str(t.trim()))
        {
            return Some(id);
        }
        match dir.parent() {
            Some(p) if p != dir => dir = p,
            _ => return None,
        }
    }
}

/// The id for a session starting in `cwd`: the nearest existing marker
/// (walking up), else a fresh marker created in `cwd` itself (`.agents/`
/// made as needed — never in an ancestor).
pub fn resolve_or_create(cwd: &Path) -> std::io::Result<Uuid> {
    if let Some(id) = resolve(cwd) {
        return Ok(id);
    }
    let path = marker_path(cwd);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let id = Uuid::now_v7();
    std::fs::write(&path, format!("{id}\n"))?;
    Ok(id)
}
