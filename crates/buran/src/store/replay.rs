//! Reader rules (ADR 0007 + ATIF RFC 0004): unknown record types are
//! skipped; a torn final line is a warning + stop; a corrupt line
//! anywhere else is fatal. Legacy (pre-0014) `TranscriptRecord` files
//! are detected by a non-ATIF line 1 and upgraded in memory (ADR 0014
//! §8 — the file on disk is never rewritten).

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use super::{SessionHead, StoreError};
use crate::atif::AtifRecord;
use crate::session::TranscriptRecord;

/// All records from a well-formed prefix of the file.
pub(super) fn replay(path: &Path) -> Result<Vec<AtifRecord>, StoreError> {
    let (records, _) = replay_inner(path)?;
    Ok(records)
}

/// Byte length of the file's well-formed prefix (the append position).
pub(super) fn good_prefix_len(path: &Path) -> Result<u64, StoreError> {
    replay_inner(path).map(|(_, len)| len)
}

/// Session head (line 1 meta + line 2 trajectory patch) from either an
/// ATIF events file or a legacy transcript (for `Store::list`/`head`).
pub(super) fn head_meta(path: &Path) -> Result<SessionHead, StoreError> {
    let file = File::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => StoreError::NotFound(
            path.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        ),
        _ => e.into(),
    })?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(StoreError::Io)?;
    let trimmed = line.trim_end_matches(['\n', '\r']);

    // Legacy head: a `TranscriptRecord::Metadata` line.
    if let Ok(TranscriptRecord::Metadata(meta)) = serde_json::from_str::<TranscriptRecord>(trimmed)
    {
        return Ok(SessionHead {
            model: meta.model,
            provider: meta.provider,
            started_at: meta.started_at,
            cwd: meta.cwd,
            forked_from: meta.forked_from,
            subagent_of: meta.subagent_of,
        });
    }
    // ATIF: line 1 is meta; the head identity lives on line 2's
    // trajectory patch.
    let meta: AtifRecord = serde_json::from_str(trimmed).map_err(|e| StoreError::Corrupt {
        path: path.to_path_buf(),
        reason: format!("head line: {e}"),
    })?;
    if !matches!(meta, AtifRecord::Meta { .. }) {
        return Err(StoreError::Corrupt {
            path: path.to_path_buf(),
            reason: "first line is not a meta head".into(),
        });
    }
    let mut line = String::new();
    reader.read_line(&mut line).map_err(StoreError::Io)?;
    let trimmed = line.trim_end_matches(['\n', '\r']);
    let record: AtifRecord = serde_json::from_str(trimmed).map_err(|e| StoreError::Corrupt {
        path: path.to_path_buf(),
        reason: format!("head event: {e}"),
    })?;
    let AtifRecord::Event { event, .. } = record else {
        return Err(StoreError::Corrupt {
            path: path.to_path_buf(),
            reason: "second line is not the trajectory head event".into(),
        });
    };
    let patch = event.trajectory.as_ref().ok_or(StoreError::Corrupt {
        path: path.to_path_buf(),
        reason: "head event carries no trajectory patch".into(),
    })?;
    let agent = patch.agent.as_ref().ok_or(StoreError::Corrupt {
        path: path.to_path_buf(),
        reason: "head patch carries no agent".into(),
    })?;
    Ok(SessionHead {
        model: agent
            .model
            .as_ref()
            .and_then(|m| m.name.clone())
            .unwrap_or_default(),
        provider: agent
            .model
            .as_ref()
            .and_then(|m| m.provider.clone())
            .unwrap_or_default(),
        started_at: event.timestamp.clone(),
        cwd: patch
            .environments
            .as_ref()
            .and_then(|e| e.first())
            .and_then(|e| e.cwd.clone())
            .map(std::path::PathBuf::from)
            .unwrap_or_default(),
        forked_from: (patch.parent_reason.as_deref() == Some("fork"))
            .then(|| patch.parent_trajectory_id.clone())
            .flatten(),
        subagent_of: (patch.parent_reason.as_deref() == Some("subagent"))
            .then(|| patch.parent_trajectory_id.clone())
            .flatten(),
    })
}

/// First user message in the transcript, normalized through
/// [`super::session_title`]. Reads a bounded prefix only.
///
/// Body damage ends the scan: a torn or corrupt line yields whatever
/// title was found before it, never an error (ADR 0007).
pub(super) fn first_user_title(path: &Path, max_chars: usize) -> Option<String> {
    const MAX_LINES: usize = 200;
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    for _ in 0..MAX_LINES {
        let mut line = String::new();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if trimmed.is_empty() {
            continue;
        }
        let Some(content) = first_user_step_text(trimmed) else {
            continue;
        };
        if content.split_whitespace().next().is_some() {
            return Some(super::session_title(&content, max_chars));
        }
    }
    None
}

/// `step.source == "user"` text from one ATIF event line, or a legacy
/// user `Message` record's text.
fn first_user_step_text(line: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    // Legacy: {"type":"message","role":"user","content":"..."}
    if value.get("type").and_then(|t| t.as_str()) == Some("message")
        && value.get("role").and_then(|r| r.as_str()) == Some("user")
    {
        return value
            .get("content")
            .and_then(|c| c.as_str())
            .map(str::to_owned);
    }
    // ATIF: {"type":"event","event":{"step":{"source":"user",...}}}
    let step = value.get("event")?.get("step")?;
    if step.get("source").and_then(|s| s.as_str()) != Some("user") {
        return None;
    }
    let parts = step.get("content")?.as_array()?;
    let text: Vec<&str> = parts
        .iter()
        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
        .collect();
    Some(text.join("\n"))
}

/// Single pass: each line is judged as it is read, and a parse failure is
/// torn-tail-tolerated only when nothing follows the failed line. ATIF
/// lines parse as [`AtifRecord`]; a legacy file's lines parse through the
/// shim; unknown ATIF row types (parse failure on valid JSON) are
/// skipped per the RFC reader rules.
fn replay_inner(path: &Path) -> Result<(Vec<AtifRecord>, u64), StoreError> {
    let file = File::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => StoreError::NotFound(
            path.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        ),
        _ => e.into(),
    })?;
    let mut reader = BufReader::new(file);
    let mut records: Vec<AtifRecord> = Vec::new();
    let mut legacy = false;
    let mut good_len = 0u64;
    let mut line_no = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(StoreError::Io)?;
        if n == 0 {
            break; // clean EOF
        }
        line_no += 1;
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if trimmed.is_empty() {
            good_len += n as u64;
            continue;
        }
        // First non-empty line decides the file dialect (ADR 0014 §8):
        // a legacy head record means the whole file replays through the
        // shim; anything else is an ATIF line.
        if !legacy
            && records.is_empty()
            && let Ok(record) = serde_json::from_str::<TranscriptRecord>(trimmed)
            && matches!(record, TranscriptRecord::Metadata(_))
        {
            legacy = true;
            records.push(crate::store::legacy::to_atif_head(&record));
            good_len += n as u64;
            continue;
        }
        if legacy {
            let record: TranscriptRecord = match serde_json::from_str(trimmed) {
                Ok(r) => r,
                Err(_) if !has_more_lines(&mut reader)? => {
                    tracing::warn!(?path, line_no, "torn final line — replay stops here");
                    break;
                }
                Err(e) => {
                    return Err(StoreError::Corrupt {
                        path: path.to_path_buf(),
                        reason: format!("line {line_no}: {e}"),
                    });
                }
            };
            if let Some(atif) = crate::store::legacy::to_atif(&record) {
                records.push(atif);
            }
            good_len += n as u64;
            continue;
        }
        match serde_json::from_str::<AtifRecord>(trimmed) {
            Ok(record) => records.push(record),
            Err(_) if is_unknown_type(trimmed) => {
                // Forward compat (RFC 0004 reader rules): skip, keep the
                // bytes (never rewrite).
                tracing::debug!(?path, line_no, "skipping unknown record type");
            }
            Err(e) if !has_more_lines(&mut reader)? => {
                tracing::warn!(?path, line_no, %e, "torn final line — replay stops here");
                break;
            }
            Err(e) => {
                return Err(StoreError::Corrupt {
                    path: path.to_path_buf(),
                    reason: format!("line {line_no}: {e}"),
                });
            }
        }
        good_len += n as u64;
    }
    Ok((records, good_len))
}

/// True when parseable JSON carrying a `type` we didn't recognize —
/// a record type from a newer buran (RFC 0004 forward compat).
fn is_unknown_type(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_owned))
        .is_some()
}

/// Peek past the current line: `Ok(false)` means the file ends right here,
/// so a parse failure on that line is a torn tail, not mid-file corruption.
fn has_more_lines(reader: &mut BufReader<File>) -> Result<bool, StoreError> {
    let mut peek = String::new();
    Ok(reader.read_line(&mut peek).map_err(StoreError::Io)? > 0)
}
