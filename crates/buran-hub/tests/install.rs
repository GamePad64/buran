//! Tests for `buran-hub install` (Task 8): unit content and the real
//! install flow against a fake `systemctl`.

use std::path::Path;

use buran_hub::install::{InstallEnv, install_with_env, unit_content};

#[test]
fn unit_content_uses_absolute_binary_path() {
    // No `buran` monolith next to the binary: the legacy standalone
    // `buran-hub serve` unit (test dirs have no sibling `buran`).
    let unit = unit_content(Path::new("/home/u/.local/bin/buran-hub"));
    assert!(unit.contains("ExecStart=/home/u/.local/bin/buran-hub serve"));
    assert!(unit.contains("[Service]"));
    assert!(unit.contains("Restart=on-failure"));
}

#[test]
fn unit_content_prefers_monolith_hub_subcommand() {
    // ADR 0022: when the `buran` monolith sits next to buran-hub, the
    // unit runs `buran hub` (Task 5).
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("buran"), b"").unwrap();
    let hub = tmp.path().join("buran-hub");
    let unit = unit_content(&hub);
    assert!(
        unit.contains(&format!(
            "ExecStart={} hub",
            tmp.path().join("buran").display()
        )),
        "unit: {unit}"
    );
}

/// The install flow must land the unit at
/// `$XDG_CONFIG_HOME/systemd/user/buran-hub.service` (the path the locator
/// checks) and drive `systemctl --user enable --now buran-hub` so the hub
/// starts immediately.
///
/// The fake `systemctl` is a shell script that appends its arguments to a
/// log file; `install_with_env` receives its path explicitly. We must not
/// rely on `PATH` here: `std::process::Command` resolves the program with
/// the *parent's* `PATH` before `.env()` applies (Task 3 precedent), so a
/// `PATH` injection would be flaky under parallel test execution.
#[test]
#[cfg(target_os = "linux")]
fn install_writes_unit_and_enables() {
    let tmp = std::env::temp_dir().join(format!(
        "buran-hub-install-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(tmp.join("config/systemd/user")).unwrap();

    // Fake systemctl: record all invocations, one per line, exit 0.
    let log = tmp.join("systemctl.log");
    let fake = tmp.join("systemctl");
    std::fs::write(
        &fake,
        format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\n", log.display()),
    )
    .unwrap();
    // chmod +x via metadata (no `chmod` dependency).
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let env = InstallEnv {
        // XDG_CONFIG_HOME injection: the unit lands under tmp/config.
        config_home: Some(tmp.join("config")),
        systemctl: fake.clone(),
    };
    install_with_env(&env, Path::new("/home/u/.local/bin/buran-hub")).unwrap();

    let unit_path = tmp.join("config/systemd/user/buran-hub.service");
    let unit = std::fs::read_to_string(&unit_path).unwrap();
    assert!(unit.contains("ExecStart=/home/u/.local/bin/buran-hub serve"));

    // Pin the install/locator gate agreement: with the same XDG_CONFIG_HOME
    // injection, the locator must gate on exactly the file install wrote.
    // (Path resolution pairing is documented at install.rs `config_root`
    // and locator.rs `unit_path`.)
    let locator_unit = buran_hub_client::locator::test_hooks::systemd_unit_path(
        &buran_hub_client::locator::test_hooks::Env {
            config_home: Some(tmp.join("config")),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(locator_unit, unit_path, "locator gate must match install");

    let calls = std::fs::read_to_string(&log).unwrap();
    let calls: Vec<Vec<String>> = calls
        .lines()
        .map(|l| l.split_whitespace().map(str::to_string).collect())
        .collect();
    assert!(
        calls.contains(&vec!["--user".into(), "daemon-reload".to_string()]),
        "expected daemon-reload call, got {calls:?}"
    );
    assert!(
        calls.contains(&vec![
            "--user".to_string(),
            "enable".to_string(),
            "--now".to_string(),
            "buran-hub".to_string()
        ]),
        "expected enable --now call, got {calls:?}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
