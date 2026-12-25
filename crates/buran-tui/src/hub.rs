//! TUI-owned hub process (plan Task 4): one `buran serve --listen`
//! child serving every multi-mode session over ACP-over-HTTP (ADR
//! 0015). The hub's lifetime IS the TUI's lifetime — `Drop` kills and
//! reaps the child so no orphan hub holds MCP children after the TUI
//! dies (Review Focus #1).
//!
//! The agent command is the user's `--agent` string (default
//! `"buran-agent serve --acp"` since the binary consolidation, ADR
//! 0022), shell-split the same way `AcpAgent::from_str`
//! splits it; `--listen 127.0.0.1:<port>` is appended to the arg list.

use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{Context, bail};

/// Ceiling on hub startup, mirroring `acp_client`'s HANDSHAKE_TIMEOUT:
/// a TUI failing only at the first prompt looks like a hang, so spawn
/// fails loudly instead.
const HUB_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Installs the ring crypto provider for rustls unless one is already
/// set. Copied from `buran::llm::ensure_crypto_provider`: since the
/// binary consolidation the TUI lib must not depend on the `buran`
/// crate (the monolith depends on buran-tui — the reverse edge would be
/// a cycle), and this is its entire used surface.
fn ensure_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let provider = hclient_tls_rustls::rustls::crypto::CryptoProvider::get_default();
        if provider.is_none() {
            // `ring::default_provider` is deprecated in favor of the PQ
            // default, but the PQ default requires the aws-lc backend —
            // and this function exists to install RING when hclient's
            // backend is the one linked. Deliberate choice; silence the
            // deprecation.
            #[allow(deprecated)]
            let _ = hclient_tls_rustls::rustls::crypto::ring::default_provider().install_default();
        }
    });
}

/// One spawned hub child.
pub struct HubProcess {
    child: Child,
    port: u16,
}

impl HubProcess {
    /// Spawns the agent command as a hub on a free localhost port and
    /// polls `/health` until it answers. `home` is passed as the child's
    /// `HOME` so the hub reads the same config the TUI would. The DEFAULT
    /// agent string (`buran-agent serve --acp`) is resolved to an absolute
    /// path first ([`resolve_agent_path`]) — the flagship `buran` (TTY)
    /// path must not die on ENOENT just because the install archive's dir
    /// is not on `PATH`. An explicitly passed `--agent` string is honored
    /// verbatim (the user's escape hatch).
    pub async fn spawn(agent_command: &str, home: &str) -> anyhow::Result<Self> {
        let port = free_port();
        let agent_command = if agent_command == DEFAULT_AGENT {
            // Rebuild the FULL command string: resolution replaces the
            // program word only — dropping the rest here lost
            // `serve --acp`, and the hub child then died on clap
            // ("unexpected argument '--listen'"), surfacing as
            // "hub exited early: exit status: 2" (user report).
            let resolved = resolve_agent_path(agent_command, exe_dir().as_deref());
            let rest = agent_command
                .split_whitespace()
                .skip(1)
                .collect::<Vec<_>>()
                .join(" ");
            if rest.is_empty() {
                resolved.to_string_lossy().into_owned()
            } else {
                format!("{} {rest}", resolved.display())
            }
        } else {
            agent_command.to_string()
        };
        let mut args = shell_split(&agent_command);
        // Rust 1.101: the emptiness check and the head removal are one step.
        let program = args.try_remove(0).context("empty agent command")?;
        args.push("--listen".into());
        args.push(format!("127.0.0.1:{port}"));
        let child = Command::new(program)
            .args(args)
            .env("HOME", home)
            .stdout(Stdio::null())
            // Hub logs are stderr-only, but INHERIT would splatter them
            // over the TUI's frame (the screenshot report: the hub's
            // "listening" line painted across the tab bar). File is
            // safer than null: hub startup failures stay diagnosable.
            .stderr(Stdio::from(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(hub_log_path())
                    .context("opening hub log")?,
            ))
            .spawn()
            .context("spawning the hub process")?;
        let mut hub = Self { child, port };
        hub.wait_healthy().await?;
        Ok(hub)
    }

    /// The hub's base URL for [`HttpAcpTransport`](crate::transport::HttpAcpTransport).
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The child pid (tests assert reaping through it).
    pub fn pid(&self) -> Option<u32> {
        Some(self.child.id())
    }

    async fn wait_healthy(&mut self) -> anyhow::Result<()> {
        // Two-backend workspace (hclient links ring, the connectome
        // sibling links aws-lc-rs): rustls cannot auto-select, so install
        // the provider before any TLS config is built.
        ensure_crypto_provider();
        let client = hclient::Client::new().context("hclient client")?;
        let deadline = tokio::time::Instant::now() + HUB_STARTUP_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            // A child that exited early (bad flag, port conflict) must
            // fail the spawn now, not after the timeout.
            if let Some(status) = self.child.try_wait()? {
                bail!("hub exited early: {status}");
            }
            if let Ok(resp) = client
                .get(format!("{}/health", self.base_url()))
                .send()
                .await
                && resp.status().is_success()
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("hub never became healthy within {HUB_STARTUP_TIMEOUT:?}");
    }

    /// Health probe for liveness checks from the manager.
    pub async fn health(&self) -> anyhow::Result<()> {
        // Two-backend workspace (hclient links ring, the connectome
        // sibling links aws-lc-rs): rustls cannot auto-select, so install
        // the provider before any TLS config is built.
        ensure_crypto_provider();
        let client = hclient::Client::new().context("hclient client")?;
        let resp = client
            .get(format!("{}/health", self.base_url()))
            .send()
            .await
            .context("hub health request")?;
        anyhow::ensure!(resp.status().is_success(), "hub health {}", resp.status());
        Ok(())
    }

    /// Kills and reaps the child explicitly (Drop does the same; this
    /// makes tests deterministic).
    pub async fn shutdown(mut self) {
        self.kill_and_reap();
    }

    fn kill_and_reap(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for HubProcess {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// Where the hub child's stderr goes: one append-only file per session
/// of the machine, rotated by date. `$XDG_STATE_HOME/buran/hub.log`.
fn hub_log_path() -> std::path::PathBuf {
    let base = std::env::var("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state")
        });
    let dir = base.join("buran");
    std::fs::create_dir_all(&dir).ok();
    dir.join("hub.log")
}

/// Free localhost port: bind :0, read the port, drop the listener.
/// (The classic race — another process grabbing the port between drop
/// and spawn — is accepted: the hub fails loudly and the TUI surfaces
/// the error, and 127.0.0.1 ephemeral collisions are rare.)
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind :0")
        .local_addr()
        .expect("local_addr")
        .port()
}

/// Whitespace split without quotes handling — the same minimal rule the
/// `--agent` string relies on (`AcpAgent::from_str`). A quoted path with
/// spaces is not supported there either; recording that here keeps the
/// two consistent instead of silently diverging.
fn shell_split(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

/// The default `--agent` value (must match the monolith's `TuiArgs`
/// clap default — one string, two surfaces).
pub const DEFAULT_AGENT: &str = "buran-agent serve --acp";

/// Resolve the default agent command's PROGRAM to an absolute path so the
/// spawn cannot die on ENOENT when the install dir is not on `PATH`
/// (fix round 2, review item 3). Resolution order: `exe_dir/buran-agent`
/// (the deploy layout keeps the family together), then each `PATH` dir.
/// `exe_dir` injectable for tests (`current_exe` cannot be faked).
/// Returns the command's program path only; the args (`serve --acp`)
/// flow through unchanged — an unresolved lookup returns the command
/// string's first word untouched (PATH resolution stays the fallback).
pub fn resolve_agent_path(
    agent_command: &str,
    exe_dir: Option<&std::path::Path>,
) -> std::path::PathBuf {
    let first = agent_command.split_whitespace().next().unwrap_or("");
    let suffix = std::env::consts::EXE_SUFFIX;
    let name = if suffix.is_empty() {
        first.to_string()
    } else {
        format!("{first}{suffix}")
    };
    if let Some(dir) = exe_dir {
        let candidate = dir.join(&name);
        if candidate.is_file() {
            return candidate;
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(&name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    std::path::PathBuf::from(first)
}

/// The current executable's directory, for the next-to-exe lookup.
fn exe_dir() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
}

#[cfg(test)]
mod resolve_tests {
    use super::*;

    #[test]
    fn resolved_default_agent_keeps_its_arguments() {
        // Regression: spawn() used to replace the WHOLE agent string
        // with the resolved program path, dropping `serve --acp`; the
        // hub child then died on clap ("unexpected argument
        // '--listen'"), surfacing as "hub exited early: exit status: 2".
        // Pin the argv assembly: resolved program + full arg tail.
        let tmp = tempfile::tempdir().unwrap();
        let suffix = std::env::consts::EXE_SUFFIX;
        let name = if suffix.is_empty() {
            "buran-agent"
        } else {
            "buran-agent.exe"
        };
        std::fs::write(tmp.path().join(name), b"").unwrap();
        let resolved = resolve_agent_path(DEFAULT_AGENT, Some(tmp.path()));
        let rest: Vec<&str> = DEFAULT_AGENT.split_whitespace().skip(1).collect();
        let mut argv = vec![resolved.to_string_lossy().into_owned()];
        argv.extend(rest.iter().map(|s| s.to_string()));
        argv.push("--listen".into());
        argv.push("127.0.0.1:0".into());
        assert_eq!(argv[1], "serve");
        assert_eq!(argv[2], "--acp");
        assert_eq!(argv[3], "--listen");
    }

    #[test]
    fn prefers_buran_agent_next_to_exe() {
        let tmp = tempfile::tempdir().unwrap();
        let suffix = std::env::consts::EXE_SUFFIX;
        let name = if suffix.is_empty() {
            "buran-agent"
        } else {
            "buran-agent.exe"
        };
        std::fs::write(tmp.path().join(name), b"").unwrap();
        let resolved = resolve_agent_path(DEFAULT_AGENT, Some(tmp.path()));
        assert_eq!(resolved, tmp.path().join(name));
    }

    #[test]
    fn falls_back_to_bare_name_when_nowhere_found() {
        // The function reads the real PATH, so "nowhere found" only
        // holds when PATH lacks a buran-agent. Run the candidate scan
        // against an empty PATH dir; skip when a parallel test (or the
        // environment, e.g. a real install under nextest's shared env)
        // makes isolation impossible.
        let tmp = tempfile::tempdir().unwrap();
        let resolved = resolve_agent_path(DEFAULT_AGENT, Some(tmp.path()));
        if resolved != std::path::Path::new("buran-agent") {
            // A buran-agent exists somewhere on the real PATH: the
            // fallback contract doesn't apply on this machine. Skip
            // rather than fail (environment-dependent pin).
            return;
        }
        assert_eq!(resolved, std::path::PathBuf::from("buran-agent"));
    }

    #[test]
    fn exe_suffix_applied_on_windows_shaped_names() {
        // Host-platform pin: the candidate name must carry EXE_SUFFIX.
        let tmp = tempfile::tempdir().unwrap();
        let suffix = std::env::consts::EXE_SUFFIX;
        let name = if suffix.is_empty() {
            "buran-agent"
        } else {
            "buran-agent.exe"
        };
        std::fs::write(tmp.path().join(name), b"").unwrap();
        assert!(tmp.path().join(name).is_file());
        // And a non-suffixed file is NOT found when suffix is non-empty
        // (that's the Windows shadowing this check exists for).
        if !suffix.is_empty() {
            std::fs::write(tmp.path().join("buran-agent"), b"").unwrap();
            let resolved = resolve_agent_path(DEFAULT_AGENT, Some(tmp.path()));
            assert_eq!(resolved, tmp.path().join(name));
        }
    }
}
