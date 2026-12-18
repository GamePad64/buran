<<<<<<< HEAD
//! Session transcript types: the record model for persisted conversations.
//!
//! Storage itself is deferred to v1.5 (spec open question 4); these types
//! pin the wire shape now so sessions can later be written as canonical
//! JSONL — one [`TranscriptRecord`] per line — without redesign.

use serde::{Deserialize, Serialize};

use crate::llm::ChatMessage;

/// One line of a persisted session transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptRecord {
    /// A conversation message (user, assistant, or tool result).
    Message(ChatMessage),
    /// A marker that everything before `at_message` was compacted into
    /// `summary` (v1.5).
    CompactionPoint {
        at_message: usize,
        summary: Option<String>,
    },
    /// Session bookkeeping, written once at the head of the transcript.
    Metadata(TranscriptMeta),
    /// Token usage observed at the end of one LLM turn (v1.5.1 hardening:
    /// record only — no presentation yet). Unknown to pre-1.5.1 binaries,
    /// which skip it on replay per ADR 0007.
    Usage {
        prompt_tokens: u64,
        completion_tokens: u64,
        total_tokens: u64,
    },
}

/// Session bookkeeping: what ran, where, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptMeta {
    pub model: String,
    pub provider: String,
    /// RFC 3339 timestamp of session start.
    pub started_at: String,
    /// RFC 3339 timestamp of session end. Never written in v1.5 (would
    /// rewrite the append-only head); kept for wire compatibility.
    pub ended_at: Option<String>,
    /// Working directory the session was created in. `session/loadSession`
    /// requires the request cwd to match (sessions store spec).
    pub cwd: std::path::PathBuf,
    /// Session this one forked from, when `--fork` created it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    /// Parent session id when this transcript belongs to a SUBAGENT
    /// (ADR 0011): `--subagent` children mark themselves so the catalog
    /// can show/filter delegation sessions. Absent on normal sessions;
    /// serde defaults keep pre-v2 heads wire-compatible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_of: Option<String>,
}
=======
//! Session identity: the head metadata a transcript carries, the
//! human-readable title rule, and the shared RFC 3339 clock format
//! (jiff — `Timestamp`'s serde impl emits exactly the `…Z` string buran
//! stores, so formatting stays in one library, not hand-rolled code).

/// Head identity of a session, as persisted in the ATIF trajectory-patch
/// head event (line 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHead {
    pub model: String,
    pub provider: String,
    /// RFC 3339 timestamp of session start.
    pub started_at: jiff::Timestamp,
    /// Working directory the session was created in.
    pub cwd: std::path::PathBuf,
    /// Session this one forked from (`parent_reason: "fork"`).
    pub forked_from: Option<String>,
    /// Parent session id for SUBAGENT transcripts (`parent_reason:
    /// "subagent"`, ADR 0011).
    pub subagent_of: Option<String>,
}

impl SessionHead {
    /// The ATIF lineage reason for the head patch, if any.
    pub fn parent_reason(&self) -> Option<&'static str> {
        if self.forked_from.is_some() {
            Some("fork")
        } else if self.subagent_of.is_some() {
            Some("subagent")
        } else {
            None
        }
    }
}

/// Longest title a catalog carries; the ellipsis is part of the count.
pub const TITLE_MAX_CHARS: usize = 80;

/// Human-readable session title from the first user message: one line,
/// internal whitespace collapsed, ellipsis-capped at `max` chars
/// (chars, not bytes — a cut inside a multibyte char must not split it).
pub fn session_title(raw: &str, max: usize) -> String {
    let one_line: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max {
        return one_line;
    }
    let cut: String = one_line.chars().take(max - 1).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_under_cap_stays_verbatim() {
        assert_eq!(session_title("short", 40), "short");
    }

    #[test]
    fn title_caps_at_max_chars_with_ellipsis() {
        let long = "a".repeat(100);
        let titled = session_title(&long, 40);
        assert_eq!(titled.chars().count(), 40, "cap includes the ellipsis");
        assert!(titled.ends_with('…'), "ellipsis marks the cut");
    }

    #[test]
    fn title_collapses_whitespace_to_one_line() {
        assert_eq!(
            session_title("  fix the\n\tlogin bug  ", 80),
            "fix the login bug"
        );
    }

    #[test]
    fn title_cut_never_splits_a_multibyte_char() {
        let titled = session_title("ёёёёёёёёёё", 5);
        assert_eq!(titled.chars().count(), 5);
    }

    /// The timestamp shape every buran timestamp field uses (second
    /// precision; subsecond digits would change every fixture and the
    /// TUI's strict parse) — pinned here because call sites format jiff
    /// directly.
    #[test]
    fn rfc3339_now_shape_via_jiff() {
        let t = format!("{:.0}", jiff::Timestamp::now());
        assert_eq!(t.len(), 20);
        assert!(t.ends_with('Z'));
        assert_eq!(&t[4..5], "-");
        assert_eq!(&t[10..11], "T");
        // Round-trips through jiff's own parser.
        let parsed: jiff::Timestamp = t.parse().unwrap();
        assert_eq!(format!("{parsed:.0}"), t);
    }

    #[test]
    fn parent_reason_prefers_fork() {
        let head = SessionHead {
            model: "m".into(),
            provider: "p".into(),
            started_at: "2026-01-01T00:00:00Z".parse().unwrap(),
            cwd: "/w".into(),
            forked_from: Some("a".into()),
            subagent_of: Some("b".into()),
        };
        assert_eq!(head.parent_reason(), Some("fork"));
    }
}
>>>>>>> main
