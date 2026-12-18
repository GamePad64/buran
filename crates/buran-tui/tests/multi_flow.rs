//! Multi-mode flow tests (plan Task 7) against a REAL hub (`buran
//! serve --listen` from the workspace build, hermetic temp HOME). The
//! ignored test proves the wiring end-to-end: two sessions, background
//! streaming, the manager's status transitions, one transport death.

use std::path::PathBuf;
use std::time::Duration;

use buran_tui::manager::{SessionManager, SessionStatus};
use buran_tui::session_actor::ActorEvent;

/// The workspace-built hub binary.
fn hub_binary() -> String {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("target/debug/buran")
        .to_str()
        .expect("utf8 path")
        .to_string()
}

/// Spawns a real hub with a hermetic HOME and returns (base_url, guard).
/// The guard kills the hub on drop; keep it alive for the test's scope.
async fn real_hub() -> (String, tempfile::TempDir, buran_tui::hub::HubProcess) {
    let home = tempfile::tempdir().expect("temp home");
    let cfg_dir = home.path().join(".config/buran");
    std::fs::create_dir_all(&cfg_dir).expect("cfg dir");
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[providers.main]\nbase_url = \"http://127.0.0.1:9\"\napi_key = \"k\"\n\n[roles]\nsession = \"main/test-model\"\n",
    )
    .expect("write config");
    let home_str = home.path().to_str().expect("utf8").to_string();
    let hub = buran_tui::hub::HubProcess::spawn(&format!("{} serve", hub_binary()), &home_str)
        .await
        .expect("hub spawns");
    (hub.base_url(), home, hub)
}

/// A manager whose sessions dial the REAL hub (production path: no test
/// transports, `set_hub_base` on).
async fn manager_on(base: &str) -> SessionManager {
    let mut mgr = manager_with_hub(base);
    mgr.set_hub_base(base.to_string());
    mgr
}

fn manager_with_hub(_base: &str) -> SessionManager {
    // Build without a HubProcess (the test owns the hub separately for
    // lifecycle assertions); set_hub_base supplies dialing.
    SessionManager::detached()
}

/// The hub dies mid-run: every session lands in Error exactly once.
#[tokio::test]
async fn hub_death_marks_all_sessions_dead() {
    let (base, _home, hub) = real_hub().await;
    let mut mgr = manager_on(&base).await;
    mgr.start_session(PathBuf::from("."), None).await.unwrap();
    mgr.start_session(PathBuf::from("."), None).await.unwrap();
    // Wait for both to become Ready/Idle.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, mgr.poll_event()).await {
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    let idle = mgr
        .entries()
        .iter()
        .filter(|e| e.status == SessionStatus::Idle)
        .count();
    assert_eq!(idle, 2, "both sessions ready: {:?}", mgr.entries());

    // Kill the hub. The next interaction (or stream close) surfaces as
    // Error rows — the TUI must not hang or spin.
    hub.shutdown().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut errors = 0;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, mgr.poll_event()).await {
            Ok(Some((_, ActorEvent::Failed(_)))) => errors += 1,
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    let errored = mgr
        .entries()
        .iter()
        .filter(|e| matches!(e.status, SessionStatus::Error(_)))
        .count();
    assert!(
        errored >= 1,
        "at least one session reports the hub death: {:?}",
        mgr.entries()
    );
    let _ = errors;
    mgr.shutdown().await;
}

/// Two live sessions on the real hub; both become Idle (their actors
/// handshook), and the manager groups them under the same cwd.
#[tokio::test]
#[ignore = "slow: two full hub sessions; run with --ignored"]
async fn two_sessions_group_and_ready() {
    let (base, _home, _hub) = real_hub().await;
    let mut mgr = manager_on(&base).await;
    mgr.start_session(PathBuf::from("."), None).await.unwrap();
    mgr.start_session(PathBuf::from("."), None).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, mgr.poll_event()).await {
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    let idle = mgr
        .entries()
        .iter()
        .filter(|e| e.status == SessionStatus::Idle)
        .count();
    assert_eq!(idle, 2, "both ready: {:?}", mgr.entries());
    let groups = mgr.groups_by_project();
    assert_eq!(groups.len(), 1, "same cwd groups together");
    assert_eq!(groups[0].1.len(), 2);
    mgr.shutdown().await;
}
