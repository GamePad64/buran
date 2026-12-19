//! `hub.json` state record: the same file the locator (Task 3) reads to
//! discover a running hub. Contains the socket path, hub pid, version, and
//! start time; written 0600 at serve start, removed on graceful shutdown.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use buran_hub_client::locator;

/// The on-disk record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HubRecord {
    pub socket: String,
    pub pid: u32,
    pub version: String,
    pub started_at: String,
}

/// Record path: `~/.local/state/buran/hub.json` (or `$XDG_STATE_HOME`),
/// shared with the locator via `state_record_path`. `override_path` exists
/// for tests.
pub fn record_path() -> PathBuf {
    locator::state_record_path()
}

/// Write the record for the current process, atomically (tmp + rename),
/// mode 0600.
pub fn write(
    socket: &std::path::Path,
    override_path: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let path = override_path.map_or_else(record_path, PathBuf::from);
    let record = HubRecord {
        socket: socket.display().to_string(),
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        started_at: humantime_now(),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&record)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Remove the record. Idempotent: a missing file is success.
pub fn remove(override_path: Option<&std::path::Path>) -> anyhow::Result<()> {
    let path = override_path.map_or_else(record_path, PathBuf::from);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Local timestamp good enough for a state record (no chrono dependency).
fn humantime_now() -> String {
    format!("{}s", jiff::Timestamp::now().as_second())
}

/// Millis since the epoch, saturating at 0 on clock-before-1970; the
/// shared helper for session ids and record timestamps.
pub(crate) fn now_millis() -> i64 {
    // Millis since the epoch; truncation is infallible:
    // |nanos| < 1e18 << i64::MAX.
    (jiff::Timestamp::now().as_nanosecond() / 1_000_000) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_and_remove_roundtrip_with_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.json");
        write(&dir.path().join("hub.sock"), Some(&path)).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let record: HubRecord = serde_json::from_str(&text).unwrap();
        assert_eq!(record.pid, std::process::id());
        assert_eq!(
            record.socket,
            dir.path().join("hub.sock").display().to_string()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        remove(Some(&path)).unwrap();
        remove(Some(&path)).unwrap(); // idempotent
        assert!(!path.exists());
    }
}
