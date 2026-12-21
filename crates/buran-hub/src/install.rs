//! `buran-hub install`: write the systemd user unit and enable it.
//!
//! The locator (`buran_hub_client::locator`) resolves a long-lived hub via
//! `$XDG_CONFIG_HOME/systemd/user/buran-hub.service` +
//! `systemctl --user start buran-hub.service`; this module writes exactly
//! the file that gate expects and starts the hub right away with
//! `enable --now`.

use std::path::{Path, PathBuf};

/// Injectable environment for tests: where the unit goes and which
/// `systemctl` binary to drive.
///
/// `systemctl` is an explicit path, not a `PATH` name: `Command` resolves
/// the program with the parent's `PATH` before `.env()` applies (Task 3
/// precedent), so tests inject the fake binary path directly.
#[derive(Debug, Clone)]
pub struct InstallEnv {
    /// Config root (normally `$XDG_CONFIG_HOME` or `$HOME/.config`).
    pub config_home: Option<PathBuf>,
    /// `systemctl` binary path.
    pub systemctl: PathBuf,
}

impl Default for InstallEnv {
    fn default() -> Self {
        Self {
            config_home: None,
            systemctl: PathBuf::from("systemctl"),
        }
    }
}

/// The systemd user unit content for a hub binary at `binary_path`.
///
/// `ExecStart` must be an absolute path: user units have no meaningful
/// `PATH`, and the locator starts the hub by unit name only. Since the
/// binary consolidation (ADR 0022) the hub surface is the monolith's
/// `buran hub` subcommand: when a `buran` binary sits next to
/// `binary_path`, the unit runs `buran hub`; otherwise the standalone
/// `buran-hub` binary is invoked with its own `serve` (legacy installs,
/// and tests whose current_exe dir has no `buran`).
pub fn unit_content(binary_path: &Path) -> String {
    let exec = match binary_path.parent() {
        Some(dir) if dir.join("buran").is_file() => {
            format!("{} hub", dir.join("buran").display())
        }
        _ => format!("{} serve", binary_path.display()),
    };
    format!(
        "[Unit]\n\
         Description=Buran session hub\n\
         \n\
         [Service]\n\
         ExecStart={exec}\n\
         Restart=on-failure\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

/// Resolve the current hub binary path: `std::env::current_exe()` is
/// authoritative at runtime; when it fails (deleted/renamed after start),
/// fall back to the well-known cargo target dir next to the build.
pub fn current_binary() -> anyhow::Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        // current_exe points at this binary (or the test harness); the
        // hub binary lives next to it.
        if let Some(dir) = exe.parent() {
            return Ok(dir.join("buran-hub"));
        }
    }
    anyhow::bail!("cannot determine the buran-hub binary path; pass one explicitly")
}

/// Resolve the config root: `$XDG_CONFIG_HOME`, else `$HOME/.config`.
///
/// Must stay in agreement with the locator gate
/// (`buran_hub_client::locator::try_systemd_start`) which checks the same
/// path in the same order — otherwise an installed unit would never be
/// found for a `systemctl --user start`.
fn config_root(env: &InstallEnv) -> anyhow::Result<PathBuf> {
    if let Some(p) = &env.config_home {
        return Ok(p.clone());
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let xdg = PathBuf::from(xdg);
        if !xdg.as_os_str().is_empty() {
            return Ok(xdg);
        }
    }
    let home = std::env::var("HOME")
        .map_err(|_| anyhow::anyhow!("neither XDG_CONFIG_HOME nor HOME is set"))?;
    Ok(PathBuf::from(home).join(".config"))
}

/// Full install: write the unit, then `systemctl --user daemon-reload` and
/// `systemctl --user enable --now buran-hub`.
///
/// `systemctl` itself is short-lived even though it starts a
/// daemon-supervised service, so `output()` is safe here (never use
/// `output()` on long-lived children — Task 3 precedent).
pub fn install_with_env(env: &InstallEnv, binary_path: &Path) -> anyhow::Result<()> {
    let dir = config_root(env)?.join("systemd/user");
    std::fs::create_dir_all(&dir)?;
    let unit_path = dir.join("buran-hub.service");
    std::fs::write(&unit_path, unit_content(binary_path))?;

    run_systemctl(env, &["--user", "daemon-reload"])?;
    run_systemctl(env, &["--user", "enable", "--now", "buran-hub"])?;
    Ok(())
}

fn run_systemctl(env: &InstallEnv, args: &[&str]) -> anyhow::Result<()> {
    let output = std::process::Command::new(&env.systemctl)
        .args(args)
        .output()
        .map_err(|e| {
            anyhow::anyhow!(
                "no systemd user session; run `buran-hub serve` manually or \
                 use the private-hub fallback ({e})"
            )
        })?;
    if !output.status.success() {
        anyhow::bail!(
            "systemctl {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// CLI entry: install (or with `print`, dump the unit to stdout without
/// touching systemd).
pub fn run(print: bool) -> anyhow::Result<()> {
    let binary = current_binary()?;
    if print {
        println!("{}", unit_content(&binary));
        return Ok(());
    }
    install_with_env(&InstallEnv::default(), &binary)?;
    eprintln!("installed and enabled buran-hub.service");
    Ok(())
}
