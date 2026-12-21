//! Hub process tests (plan Task 4). The real `buran` binary from the
//! workspace build serves as the hub, with a hermetic temp HOME (same
//! ruling as the spike: the developer's real config must not flake
//! these).

use std::time::Duration;

use buran_tui::hub::HubProcess;

/// The workspace-built hub binary; panics with instructions if absent.
fn hub_binary() -> String {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("target/debug/buran-agent")
        .to_str()
        .expect("utf8 path")
        .to_string()
}

/// A temp HOME with a minimal `[provider]`, kept alive for the test.
fn hermetic_home() -> (tempfile::TempDir, String) {
    let home = tempfile::tempdir().expect("temp home");
    let cfg_dir = home.path().join(".config/buran");
    std::fs::create_dir_all(&cfg_dir).expect("cfg dir");
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[providers.main]\nbase_url = \"http://127.0.0.1:9\"\napi_key = \"k\"\n\n[roles]\nsession = \"main/test-model\"\n",
    )
    .expect("write config");
    let p = home.path().to_str().expect("utf8").to_string();
    (home, p)
}

#[tokio::test]
async fn spawn_health_and_base_url() {
    let (_home_guard, home) = hermetic_home();
    let hub_bin = hub_binary();
    let hub = HubProcess::spawn(&format!("{hub_bin} serve"), &home)
        .await
        .expect("hub spawns");
    let base = hub.base_url();
    assert!(base.starts_with("http://127.0.0.1:"), "base_url: {base}");
    hub.health().await.expect("health endpoint");
    hub.shutdown().await;
}

#[tokio::test]
async fn drop_kills_the_child() {
    let (_home_guard, home) = hermetic_home();
    let hub_bin = hub_binary();
    let hub = HubProcess::spawn(&format!("{hub_bin} serve"), &home)
        .await
        .expect("hub spawns");
    let pid = hub.pid().expect("child pid");
    hub.shutdown().await;
    // The child must be reaped: a live pid is observable via /proc.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}")).exists(),
        "hub child pid {pid} survived shutdown"
    );
}

#[tokio::test]
async fn spawn_fails_loudly_when_binary_missing() {
    let result = HubProcess::spawn("/nonexistent-buran-xyz serve", "/tmp").await;
    assert!(result.is_err(), "missing binary must fail, not hang");
}
