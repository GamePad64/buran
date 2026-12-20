//! Session catalog (ADR 0020): the disk store is the record; the registry
//! only mirrors hub-managed children. Listing = store head-scan (mtime-
//! cached) with registry rows merged on top by store_id.

use std::path::Path;
use std::time::SystemTime;

use serde::Serialize;

use crate::registry::{RegistryHandle, SessionState};

/// One catalog row: a transcript in the store, optionally enriched by the
/// hub-managed child that owns it.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogRow {
    /// ATIF transcript id.
    pub id: String,
    /// Same as `id` today; explicit for clients.
    pub store_id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub started_at: String,
    pub project_id: Option<String>,
    pub forked_from: Option<String>,
    pub subagent: bool,
    /// The hub session id, when a hub-managed child owns this transcript.
    pub hub_id: Option<String>,
    /// `"live"` or `"dead: <reason>"` for hub-managed children; `null`
    /// for plain store rows.
    pub state: Option<String>,
    /// `true` = no hub-managed child backs the row (pure store row).
    pub archived: bool,
}

/// Single-entry scan cache: the store listing keyed on the sessions-dir
/// mtime. Registry children create/delete transcript files, so the mtime
/// moves on session create/close — exactly when a rescan is wanted.
/// Any mtime mismatch or metadata read error falls back to a fresh scan.
pub struct CatalogCacheData {
    pub(crate) dir_mtime: SystemTime,
    pub(crate) rows: Vec<CatalogRow>,
}

type CatalogCache = tokio::sync::Mutex<Option<CatalogCacheData>>;

/// Read the store listing, honoring a single-entry mtime cache. `cache`
/// is `None` before the first call (no cache yet).
async fn scan_rows(store_root: &Path, cache: &CatalogCache) -> Vec<CatalogRow> {
    // Store::list() is a bounded head-scan (sync I/O), acceptable at
    // list-call frequency; still parked on the blocking pool so a big
    // catalog never stalls the hub's async threads.
    let root = store_root.to_path_buf();
    let fresh = tokio::task::spawn_blocking(move || {
        buran_core::store::Store::new(root)
            .list()
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();

    // Cache check happens on the async side against the CURRENT dir
    // mtime: the scan above races the cache decision benignly (a row
    // missed this call is caught on the next, since the mtime that moved
    // will still mismatch the stale cache).
    let mtime = std::fs::metadata(store_root)
        .ok()
        .and_then(|m| m.modified().ok());
    let mut guard = cache.lock().await;
    if let (Some(mtime), Some(cached)) = (mtime, guard.as_ref())
        && cached.dir_mtime == mtime
    {
        return cached.rows.clone();
    }
    let rows: Vec<CatalogRow> = fresh
        .into_iter()
        .map(|info| CatalogRow {
            store_id: info.id.clone(),
            id: info.id,
            cwd: info.meta.cwd.to_string_lossy().into_owned(),
            title: info.title,
            started_at: info.meta.started_at.to_string(),
            project_id: info.meta.project_id.map(|p| p.to_string()),
            forked_from: info.meta.forked_from,
            subagent: info.subagent_of.is_some(),
            hub_id: None,
            state: None,
            archived: true,
        })
        .collect();
    if let Some(mtime) = mtime {
        *guard = Some(CatalogCacheData {
            dir_mtime: mtime,
            rows: rows.clone(),
        });
    }
    rows
}

/// Merge the (cached) store scan with the live registry. Registry rows
/// are re-read fresh on EVERY call: the cache covers only the disk scan.
pub async fn list(
    store_root: &Path,
    registry: &RegistryHandle,
    scan_cache: &CatalogCache,
) -> Vec<CatalogRow> {
    let mut rows = scan_rows(store_root, scan_cache).await;
    for entry in registry.list().await {
        let state = Some(match &entry.state {
            SessionState::Live => "live".to_string(),
            SessionState::Dead { reason } => format!("dead: {reason}"),
        });
        // Merge: a registry child enriches its store row by store_id;
        // a child with no transcript yet (died before session/new) is
        // appended as its own row.
        match rows
            .iter()
            .position(|r| Some(&r.store_id) == entry.store_id.as_ref())
        {
            Some(i) => {
                rows[i].hub_id = Some(entry.id);
                rows[i].state = state;
                rows[i].archived = false;
            }
            None => rows.push(CatalogRow {
                id: entry.id.clone(),
                store_id: entry.store_id.unwrap_or_default(),
                cwd: entry.cwd,
                title: None,
                started_at: String::new(),
                project_id: None,
                forked_from: None,
                subagent: false,
                hub_id: Some(entry.id),
                state,
                archived: false,
            }),
        }
    }
    rows
}
