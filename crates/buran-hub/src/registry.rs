//! Session registry: which agent sessions the hub has spawned or attached,
//! and their current state. A `Registry` is cheap to clone (`RegistryHandle`
//! is an `Arc`), and every accessor is async so the server loop can share it
//! across connection tasks without blocking the runtime.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;

/// Default socket path. Final-fix M2: ONE canonical implementation lives
/// in `buran_hub_client::locator` (the client and the hub must agree on
/// where to meet); the hub re-exports it. (The pre-fix hub copy fell back
/// to `/tmp/buran/hub.sock` while the locator fell back to the state dir
/// — two "defaults" that disagreed.)
pub use buran_hub_client::locator::default_socket_path;

/// Lifecycle state of one hub-managed session.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum SessionState {
    /// Agent process is alive and the session is usable.
    Live,
    /// Agent exited; `reason` records how (exit code or signal text).
    Dead { reason: String },
}

/// One registered session.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SessionEntry {
    /// Hub-wide session id: `hub-<millis>-<n>` (per-connection counter,
    /// minted by `server::mint_session_id`; NOT uuidv7 — ids sort
    /// chronologically because the millis prefix dominates).
    pub id: String,
    /// Working directory the session's agent was spawned with.
    pub cwd: String,
    /// Agent binary + args that produced the child.
    pub agent_bin: String,
    pub state: SessionState,
    /// The child's own transcript id (`01a28f…` ATIF id): the id a
    /// RESURRECTED agent must `--resume`. None while the child never
    /// answered `session/new`; recorded from the ProcessLink right
    /// after the first successful spawn.
    pub store_id: Option<String>,
    /// Lineage marker (ADR 0019 spawn): `Some(caller_id)` for sessions the
    /// subagents facade spawned — the runtime authority for the depth rule
    /// (a caller whose own entry is marked cannot spawn again) and the
    /// `max_children` cap's count of live children. Top-level sessions are
    /// `None`.
    pub subagent_of: Option<String>,
}

#[cfg(test)]
fn test_entry(id: &str, cwd: &str) -> SessionEntry {
    SessionEntry {
        store_id: None,
        subagent_of: None,
        id: id.to_string(),
        cwd: cwd.to_string(),
        agent_bin: "buran serve".to_string(),
        state: SessionState::Live,
    }
}

/// Shared registry core; clone freely.
#[derive(Clone, Debug, Default)]
pub struct RegistryHandle {
    inner: Arc<Mutex<HashMap<String, SessionEntry>>>,
}

impl RegistryHandle {
    /// Insert or replace an entry.
    pub async fn upsert(&self, entry: SessionEntry) {
        self.inner.lock().await.insert(entry.id.clone(), entry);
    }

    /// Snapshot of all entries (arbitrary order).
    pub async fn list(&self) -> Vec<SessionEntry> {
        self.inner.lock().await.values().cloned().collect()
    }

    /// One entry by id.
    pub async fn get(&self, id: &str) -> Option<SessionEntry> {
        self.inner.lock().await.get(id).cloned()
    }

    /// Remove an entry (session closed cleanly).
    pub async fn remove(&self, id: &str) -> Option<SessionEntry> {
        self.inner.lock().await.remove(id)
    }

    /// Mark a session dead with a human-readable reason. Missing sessions
    /// are a no-op (the child can exit before/after deregistration races).
    pub async fn mark_dead(&self, id: &str, reason: String) {
        if let Some(entry) = self.inner.lock().await.get_mut(id) {
            entry.state = SessionState::Dead { reason };
        }
    }
}

/// Owned registry; hand `handle()` clones to connection tasks.
#[derive(Debug, Default)]
pub struct Registry {
    handle: RegistryHandle,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn handle(&self) -> RegistryHandle {
        self.handle.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn register_and_list() {
        let reg = Registry::new();
        let h = reg.handle();
        let entry = test_entry("s1", "/tmp/proj");
        h.upsert(entry.clone()).await;
        assert_eq!(h.list().await.len(), 1);
        assert_eq!(h.get("s1").await.unwrap().cwd, "/tmp/proj");
    }

    #[tokio::test]
    async fn dead_session_marks_state() {
        let reg = Registry::new();
        let h = reg.handle();
        h.upsert(test_entry("s1", "/p")).await;
        h.mark_dead("s1", "agent exited: 1".to_string()).await;
        let e = h.get("s1").await.unwrap();
        assert!(matches!(e.state, SessionState::Dead { .. }));
    }

    #[test]
    fn socket_path_defaults_to_xdg_runtime() {
        // Edition 2024 makes env mutation unsafe; this test binary runs
        // tests sequentially by default, so the mutation is race-free here.
        // SAFETY: single-threaded test, no concurrent env readers.
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1000");
        }
        assert_eq!(
            default_socket_path(),
            std::path::PathBuf::from("/run/user/1000/buran/hub.sock")
        );
        unsafe {
            std::env::remove_var("XDG_RUNTIME_DIR");
        }
        // Without the runtime dir, the SHARED locator implementation
        // (not a hub-local copy) picks the state dir — the same place a
        // locating client looks, which is the M2 point.
        assert!(
            default_socket_path()
                .to_string_lossy()
                .ends_with("buran/hub.sock"),
            "{:?}",
            default_socket_path()
        );
    }
}
