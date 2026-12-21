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
    /// `HOME` so the hub reads the same config the TUI would.
    pub async fn spawn(agent_command: &str, home: &str) -> anyhow::Result<Self> {
        let port = free_port();
        let mut args = shell_split(agent_command);
        if args.is_empty() {
            bail!("empty agent command");
        }
        let program = args.remove(0);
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
