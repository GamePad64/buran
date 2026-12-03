//! Peers admitted by a connectome first contact.
//!
//! An inbound session whose crypto-id is not in this set is closed before
//! the dialect handshake (see `connectome_server`). The only way in is
//! dialing the hub's published link; that path calls [`KnownPeers::record`].
//! Later sessions from the same id skip the bootstrap.
//!
//! The file is `<state dir>/buran/known_peers.json` — the same directory as
//! `hub.json` (`$XDG_STATE_HOME/buran` or `~/.local/state/buran`). Mode
//! 0600: a peer id names a machine, so it gets the same treatment as the
//! state record and the connectome seed.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context;

/// On-disk set. Hex is lowercase, 68 chars, the HubLink `i` encoding.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct File {
    peers: Vec<String>,
}

#[derive(Debug)]
struct Inner {
    path: PathBuf,
    peers: Vec<[u8; 34]>,
}

/// Shared admission list. `record` flushes the whole set (tmp + rename,
/// mode 0600) so a crash cannot drop a first contact that already
/// completed.
#[derive(Debug, Clone)]
pub struct KnownPeers {
    inner: Arc<Mutex<Inner>>,
}

/// `<state dir>/buran/known_peers.json`, beside `hub.json`.
pub fn default_path() -> PathBuf {
    buran_hub_client::locator::state_record_path().with_file_name("known_peers.json")
}

impl KnownPeers {
    /// Load `path`. A missing file is an empty set. A corrupt file is an
    /// error: treating it as empty would re-open the gate for every peer
    /// the hub had already admitted.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let peers = match std::fs::read_to_string(path) {
            Ok(text) => {
                let file: File = serde_json::from_str(&text)
                    .with_context(|| format!("parsing {}", path.display()))?;
                file.peers
                    .iter()
                    .map(|hex| decode_id(hex))
                    .collect::<Result<Vec<_>, _>>()
                    .with_context(|| format!("peer id in {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                path: path.to_path_buf(),
                peers,
            })),
        })
    }

    /// Load [`default_path`].
    pub fn open_default() -> anyhow::Result<Self> {
        Self::open(&default_path())
    }

    /// True when `peer` has completed a first contact.
    pub fn contains(&self, peer: &[u8; 34]) -> bool {
        self.inner
            .lock()
            .expect("known_peers lock")
            .peers
            .iter()
            .any(|p| p == peer)
    }

    /// Record a first contact. Idempotent: a repeat does not rewrite the file.
    pub fn record(&self, peer: &[u8; 34]) -> anyhow::Result<()> {
        let mut guard = self.inner.lock().expect("known_peers lock");
        if guard.peers.iter().any(|p| p == peer) {
            return Ok(());
        }
        guard.peers.push(*peer);
        if let Err(e) = flush(&guard.path, &guard.peers) {
            guard.peers.pop();
            return Err(e);
        }
        Ok(())
    }
}

fn flush(path: &Path, peers: &[[u8; 34]]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = File {
        peers: peers.iter().map(hex).collect(),
    };
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&file)?)?;
    // set_permissions, not create-mode: umask would otherwise widen 0600.
    // rename keeps the mode on Linux.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn hex(bytes: &[u8; 34]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(68);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn decode_id(s: &str) -> anyhow::Result<[u8; 34]> {
    let bytes = s.as_bytes();
    if bytes.len() != 68 {
        anyhow::bail!("peer id must be 68 lowercase hex chars");
    }
    let mut out = [0u8; 34];
    for (i, chunk) in bytes.chunks(2).enumerate() {
        let hi = hex_val(chunk[0])?;
        let lo = hex_val(chunk[1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_val(b: u8) -> anyhow::Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        _ => anyhow::bail!("peer id must be lowercase hex"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn id(byte: u8) -> [u8; 34] {
        [byte; 34]
    }

    #[test]
    fn known_peers_file_is_0600_and_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buran").join("known_peers.json");
        let peers = KnownPeers::open(&path).expect("missing file is an empty set");
        assert!(!peers.contains(&id(1)));
        peers.record(&id(1)).unwrap();
        peers.record(&id(2)).unwrap();
        // Idempotent: a repeat must not duplicate or rewrite permissions away.
        peers.record(&id(1)).unwrap();
        assert!(peers.contains(&id(1)));
        assert!(peers.contains(&id(2)));
        assert!(!peers.contains(&id(3)));

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "peer list is owner-read/write only");

        drop(peers);
        let reopened = KnownPeers::open(&path).expect("reopen");
        assert!(reopened.contains(&id(1)), "record survives reopen");
        assert!(reopened.contains(&id(2)));
        assert!(!reopened.contains(&id(3)));
    }

    #[test]
    fn corrupt_known_peers_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_peers.json");
        std::fs::write(&path, "{ not json").unwrap();
        assert!(KnownPeers::open(&path).is_err());
    }
}
