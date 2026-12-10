//! Session identity: the head metadata a transcript carries, the
//! human-readable title rule, and the shared RFC 3339 clock format.

/// Head identity of a session, as persisted in the ATIF trajectory-patch
/// head event (line 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHead {
    pub model: String,
    pub provider: String,
    /// RFC 3339 timestamp of session start.
    pub started_at: String,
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

/// Current UTC time as an RFC 3339 string. Hand-rolled civil-from-days
/// conversion (Howard Hinnant's algorithm) — no chrono/jiff dependency for
/// one timestamp.
pub fn rfc3339_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Civil-from-days algorithm (Howard Hinnant), UTC.
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mth = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mth <= 2 { y + 1 } else { y };
    format!("{y:04}-{mth:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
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

    #[test]
    fn rfc3339_now_has_the_pinned_shape() {
        let t = rfc3339_now();
        assert_eq!(t.len(), 20);
        assert!(t.ends_with('Z'));
        assert_eq!(&t[4..5], "-");
        assert_eq!(&t[10..11], "T");
    }

    #[test]
    fn parent_reason_prefers_fork() {
        let head = SessionHead {
            model: "m".into(),
            provider: "p".into(),
            started_at: "t".into(),
            cwd: "/w".into(),
            forked_from: Some("a".into()),
            subagent_of: Some("b".into()),
        };
        assert_eq!(head.parent_reason(), Some("fork"));
    }
}
