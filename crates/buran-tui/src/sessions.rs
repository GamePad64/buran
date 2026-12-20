//! Session catalog for the picker. The TUI crate has no dependency on the
//! buran store (the ACP stdio seam is the contract — same ruling as
//! `latest_session_id`), so this re-implements the two rules the picker
//! needs: the title is the first user message, and uuidv7 filenames sort
//! chronologically. It reads a bounded head of each file, never a full
//! transcript.
//!
//! `loadSession` pins to project identity (ADR 0020), so the picker
//! splits the catalog: loadable rows (same project; cwd equality when a
//! side has no marker) and a count of the rest. A row you cannot open is
//! a trap; a count is not.

use std::path::{Path, PathBuf};

use buran_core::session::{TITLE_MAX_CHARS, session_title};

/// One catalog row the picker can render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub id: String,
    /// First user message, whitespace-collapsed and ellipsis-capped.
    /// `None` while the session has no user message.
    pub title: Option<String>,
    /// Session start instant (RFC 3339 as the hub catalog carries it).
    /// `None` for registry rows that have no transcript yet — the age
    /// cell stays blank.
    pub started_at: Option<jiff::Timestamp>,
    pub cwd: PathBuf,
    /// True when no hub-managed child exists for this row; such rows are
    /// still selectable (loading goes through `session/load` with the
    /// transcript id), just tagged in the picker.
    pub archived: bool,
}

/// What the picker shows: loadable rows (newest first) and how many
/// sessions live in other directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerCatalog {
    pub rows: Vec<SessionRow>,
    pub hidden: usize,
}

/// The hub-backed catalog (Task 12): `_buran/hubListSessions` rows mapped
/// into picker rows. The split follows the pin rule (ADR 0020): the pin
/// is project identity, not the path — a session created anywhere in
/// this project loads from any of its subdirectories. When either side
/// lacks a project id (old hub rows, registry rows without a transcript,
/// marker-less cwd), the comparison falls back to the historical cwd
/// equality. Everything else is a hidden count. Rows carry title and
/// start stamp from the enriched catalog; the title falls back to the
/// cwd's basename, and registry rows without a transcript (empty
/// `started_at`) get no age — the cell stays blank rather than showing
/// a bogus value.
pub fn hub_catalog(
    rows: &[crate::acp_client::HubSessionRow],
    here: &Path,
) -> (Vec<SessionRow>, usize) {
    let here_project = buran_core::project::resolve(here);
    let mut loadable = Vec::new();
    let mut hidden = 0usize;
    let mut sorted = rows.to_vec();
    // Ids sort chronologically — agent transcript ids are uuidv7 (the
    // store mints `Uuid::now_v7`), so lexicographic == chronological;
    // newest first.
    sorted.sort_by(|a, b| b.id.cmp(&a.id));
    for row in sorted {
        let cwd = PathBuf::from(&row.cwd);
        let row_project: Option<uuid::Uuid> =
            row.project_id.as_deref().and_then(|s| s.parse().ok());
        let loadable_here = match (row_project, here_project) {
            (Some(row_id), Some(here_id)) => row_id == here_id,
            _ => cwd == here,
        };
        if loadable_here {
            // Title fallback: the project directory name — enough for
            // recognition when no first user message exists yet.
            let title = row
                .title
                .clone()
                .or_else(|| cwd.file_name().map(|n| n.to_string_lossy().into_owned()));
            loadable.push(SessionRow {
                id: row.id.clone(),
                title,
                started_at: row.started_at.as_deref().and_then(|s| s.parse().ok()),
                cwd,
                archived: row.archived,
            });
        } else {
            hidden += 1;
        }
    }
    (loadable, hidden)
}

// The title rule (`session_title` + `TITLE_MAX_CHARS`) is shared through
// `buran-core`, so the picker and the store cannot drift apart.

/// "12m", "3h", "2d", "4w" — coarse on purpose: the picker is for
/// recognition, not timestamps. A future stamp (clock skew) renders as
/// "0s" rather than a negative age.
pub fn relative_age(started_at: jiff::Timestamp, now: jiff::Timestamp) -> String {
    let secs = (now - started_at).as_secs().max(0) as u64;
    let (n, unit) = if secs < 60 {
        (secs, "s")
    } else if secs < 3600 {
        (secs / 60, "m")
    } else if secs < 86_400 {
        (secs / 3600, "h")
    } else if secs < 7 * 86_400 {
        (secs / 86_400, "d")
    } else {
        (secs / (7 * 86_400), "w")
    };
    format!("{n}{unit}")
}

/// Scans `root` for `*.jsonl`, keeps rows whose cwd equals `here`, counts
/// the rest. Newest first (uuidv7 stem order, reversed). A file whose head
/// is not metadata is skipped: it cannot be loaded, and listing it would
/// offer a row that errors. Filenames are uuidv7 transcripts (the store
/// mints `Uuid::now_v7`), so stem order is chronological.
pub fn catalog(root: &Path, here: &Path) -> PickerCatalog {
    let mut loadable = Vec::new();
    let mut hidden = 0usize;
    let Ok(entries) = std::fs::read_dir(root) else {
        return PickerCatalog {
            rows: loadable,
            hidden,
        };
    };
    let mut found: Vec<SessionRow> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".atif-e.jsonl")?.to_string();
            read_row(&entry.path(), id)
        })
        .collect();
    // uuidv7: lexicographic == chronological. Newest first.
    found.sort_by(|a, b| b.id.cmp(&a.id));
    for row in found {
        if row.cwd == here {
            loadable.push(row);
        } else {
            hidden += 1;
        }
    }
    PickerCatalog {
        rows: loadable,
        hidden,
    }
}

/// Store root read from `$HOME` — the same XDG path the spawned `serve`
/// writes (see `acp_client::store_root` for the shared-HOME ruling; the
/// function is duplicated here because `main.rs`'s module tree is the
/// binary's, and the picker is driven from there).
pub fn store_root() -> std::path::PathBuf {
    dirs::state_dir()
        .or_else(dirs::data_dir)
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_default();
            std::path::Path::new(&home).join(".local/state")
        })
        .join("buran/sessions")
}

/// Head metadata plus the first user message, scanning at most a few
/// hundred lines. Body damage ends the scan; a title found before it
/// still stands.
fn read_row(path: &Path, id: String) -> Option<SessionRow> {
    const MAX_LINES: usize = 200;
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let mut started_at = None;
    let mut cwd = None;
    let mut title = None;
    for i in 0..MAX_LINES {
        let mut line = String::new();
        let n = std::io::BufRead::read_line(&mut reader, &mut line).ok()?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            break;
        };
        if i == 0 {
            // Line 1: ATIF meta header.
            if value.get("type").and_then(|t| t.as_str()) != Some("meta") {
                return None;
            }
        } else if started_at.is_none() {
            // Line 2: the head trajectory patch carries the identity.
            let patch = value.get("event").and_then(|e| e.get("trajectory"))?;
            started_at = value
                .get("event")
                .and_then(|e| e.get("timestamp"))
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok());
            cwd = patch
                .get("environments")
                .and_then(|e| e.get(0))
                .and_then(|e| e.get("cwd"))
                .and_then(|v| v.as_str())
                .map(PathBuf::from);
        } else if title.is_none() {
            // A user step: {"type":"event","event":{"step":{"source":"user",...}}}
            let Some(step) = value.get("event").and_then(|e| e.get("step")) else {
                continue;
            };
            if step.get("source").and_then(|s| s.as_str()) != Some("user") {
                continue;
            }
            let text: String = step
                .get("content")
                .and_then(|c| c.as_array())
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            if text.split_whitespace().next().is_some() {
                title = Some(session_title(&text, TITLE_MAX_CHARS));
                break;
            }
        }
    }
    Some(SessionRow {
        id,
        title,
        started_at: Some(started_at?),
        cwd: cwd?,
        archived: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_session(dir: &Path, id: &str, cwd: &str, ask: Option<&str>) {
        let mut body = format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "meta",
                "meta": {"schema_version": "ATIF-v2.0", "document_type": "events"}
            }),
            serde_json::json!({
                "type": "event", "event": {
                    "event_id": "head", "timestamp": "2026-11-12T00:00:00Z",
                    "trajectory": {
                        "status": "running",
                        "agent": {"name": "buran", "model": {"name": "m", "provider": "p"}},
                        "environments": [{"cwd": cwd}]
                    }
                }
            })
        );
        if let Some(ask) = ask {
            body.push_str(&format!(
                "{}\n",
                serde_json::json!({
                    "type": "event", "event": {"event_id": "e1", "timestamp": "2026-11-12T00:00:01Z",
                        "step": {"source": "user", "content": [{"type": "text", "text": ask}]}}
                })
            ));
        }
        std::fs::write(dir.join(format!("{id}.atif-e.jsonl")), body).unwrap();
    }

    #[test]
    fn catalog_keeps_matching_cwd_newest_first_and_counts_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        write_session(
            dir.path(),
            "01940000-0000-7000-8000-000000000001",
            "/proj",
            Some("older"),
        );
        write_session(
            dir.path(),
            "01940000-0000-7000-8000-000000000003",
            "/proj",
            Some("newer"),
        );
        write_session(
            dir.path(),
            "01940000-0000-7000-8000-000000000002",
            "/other",
            Some("elsewhere"),
        );

        let cat = catalog(dir.path(), Path::new("/proj"));
        assert_eq!(cat.rows.len(), 2);
        assert_eq!(cat.rows[0].id, "01940000-0000-7000-8000-000000000003");
        assert_eq!(cat.rows[0].title.as_deref(), Some("newer"));
        assert_eq!(cat.rows[1].title.as_deref(), Some("older"));
        assert_eq!(cat.hidden, 1);
    }

    #[test]
    fn empty_session_has_no_title_but_still_lists() {
        let dir = tempfile::tempdir().unwrap();
        write_session(
            dir.path(),
            "01940000-0000-7000-8000-000000000001",
            "/proj",
            None,
        );
        let cat = catalog(dir.path(), Path::new("/proj"));
        assert_eq!(cat.rows[0].title, None);
    }

    #[test]
    fn missing_store_is_an_empty_catalog() {
        let cat = catalog(Path::new("/no/such/store"), Path::new("/proj"));
        assert!(cat.rows.is_empty());
        assert_eq!(cat.hidden, 0);
    }

    fn hub_row(
        id: &str,
        cwd: &str,
        title: Option<&str>,
        started_at: Option<&str>,
        archived: bool,
    ) -> crate::acp_client::HubSessionRow {
        crate::acp_client::HubSessionRow {
            id: id.into(),
            cwd: cwd.into(),
            state: "live".into(),
            title: title.map(str::to_owned),
            started_at: started_at.map(str::to_owned),
            archived,
            project_id: None,
        }
    }

    #[test]
    fn hub_catalog_maps_title_stamp_and_archived_flag() {
        let rows = [
            hub_row(
                "01940000-0000-7000-8000-000000000001",
                "/proj",
                Some("the question"),
                Some("2026-12-20T00:00:00Z"),
                false,
            ),
            hub_row(
                "01940000-0000-7000-8000-000000000002",
                "/proj",
                None,
                Some(""),
                true,
            ),
        ];
        let (loadable, hidden) = hub_catalog(&rows, Path::new("/proj"));
        assert_eq!(hidden, 0);
        // Newest first: the registry row (empty stamp) sorts after the
        // transcript row but still lists, tagged archived.
        assert_eq!(loadable[1].title.as_deref(), Some("the question"));
        assert_eq!(
            loadable[1].started_at.map(|t| t.to_string()),
            Some("2026-12-20T00:00:00Z".to_string())
        );
        assert!(!loadable[1].archived);
        // No title in the catalog: fall back to the cwd basename; no
        // transcript: no parseable instant (None, blank age later).
        assert_eq!(
            loadable[0].title.as_deref(),
            Some("proj"),
            "cwd basename fallback"
        );
        assert_eq!(loadable[0].started_at, None);
        assert!(loadable[0].archived);
    }

    #[test]
    fn hub_catalog_splits_by_project_identity_with_cwd_fallback() {
        // Project marker in a tempdir; the session was created in a
        // SIBLING subdirectory of the same project — cwd differs, project
        // id matches, so the row is loadable ("projects move, history
        // follows the marker", ADR 0020).
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(proj.join(".agents")).unwrap();
        std::fs::write(
            proj.join(".agents/project-id"),
            "01940000-0000-7000-8000-00000000aaaa\n",
        )
        .unwrap();
        let sub = proj.join("src/deep");
        std::fs::create_dir_all(&sub).unwrap();

        let same_project = crate::acp_client::HubSessionRow {
            cwd: proj.join("src").to_string_lossy().into_owned(),
            project_id: Some("01940000-0000-7000-8000-00000000aaaa".into()),
            ..hub_row("01940000-0000-7000-8000-000000000001", "", None, None, true)
        };
        let other_project = crate::acp_client::HubSessionRow {
            cwd: dir.path().join("elsewhere").to_string_lossy().into_owned(),
            project_id: Some("01940000-0000-7000-8000-00000000bbbb".into()),
            ..hub_row("01940000-0000-7000-8000-000000000002", "", None, None, true)
        };
        // No ids on either side -> cwd equality fallback.
        let no_ids = hub_row(
            "01940000-0000-7000-8000-000000000003",
            "/elsewhere",
            None,
            None,
            false,
        );

        let (loadable, hidden) = hub_catalog(&[other_project, same_project, no_ids], &sub);
        assert_eq!(
            loadable.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["01940000-0000-7000-8000-000000000001"]
        );
        assert_eq!(hidden, 2, "other project + cwd fallback mismatch");
    }

    /// Raw old-hub JSON (no title/started_at/archived/project_id fields):
    /// the mapping must default every missing field without panicking.
    #[test]
    fn list_sessions_defaults_old_hub_rows() {
        let raw = serde_json::json!({
            "sessions": [
                {"id": "01940000-0000-7000-8000-000000000001", "cwd": "/proj"},
                {"hub_id": "s1", "cwd": "/tmp/proj", "state": "live"}
            ]
        });
        let rows = crate::acp_client::rows_from_catalog(&raw);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "01940000-0000-7000-8000-000000000001");
        assert_eq!(rows[0].title, None);
        assert_eq!(rows[0].started_at, None);
        assert!(!rows[0].archived);
        assert_eq!(rows[0].project_id, None);
        assert_eq!(rows[1].id, "s1");
        assert_eq!(rows[1].state, "live");
    }

    #[test]
    fn relative_age_buckets() {
        // 2026-11-12T00:00:00Z == a fixed instant; ages measured from it.
        let t: jiff::Timestamp = "2026-11-12T00:00:00Z".parse().unwrap();
        let at = |secs: i64| t + jiff::Span::new().seconds(secs);
        assert_eq!(relative_age(t, at(90)), "1m");
        assert_eq!(relative_age(t, at(3 * 3600)), "3h");
        assert_eq!(relative_age(t, at(2 * 86_400)), "2d");
        assert_eq!(relative_age(t, at(-5)), "0s", "future stamp, not negative");
    }
}
