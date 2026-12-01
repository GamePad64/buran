//! Hub locator: find (or start) a buran-hub instance for a client.
//!
//! Precedence: explicit path > `BURAN_HUB_SOCKET` env > state record
//! (`hub.json`, only when its recorded pid is alive) > systemd user unit >
//! private spawn. Every candidate is a unix socket that must answer the
//! `b'J'` dialect handshake to count.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::process::Command;

use crate::transport::{ConnectError, SocketConnection};

/// Environmental knobs the locator reads; injectable for tests (`Env` is
/// `pub` only through `test_hooks`).
#[derive(Debug, Clone, Default)]
pub struct Env {
    /// Directory prepended to `PATH` when invoking `systemctl` (tests inject
    /// a fake script).
    pub path_prepend: Option<PathBuf>,
    /// `HOME` override for locating `~/.config/systemd/user/...` (tests).
    pub home: Option<PathBuf>,
    /// `XDG_CONFIG_HOME` override: preferred over `home` for the unit
    /// path, matching `buran_hub::install` (which writes the unit there)
    /// and systemd's own user-unit lookup.
    pub config_home: Option<PathBuf>,
    /// Unit-directory override (tests); production gates on
    /// `$HOME/.config/systemd/user/buran-hub.service` existing.
    pub unit_dir: Option<PathBuf>,
}

/// Errors while locating or starting a hub.
#[derive(Debug, thiserror::Error)]
pub enum LocateError {
    #[error("failed to connect to hub socket at {path}")]
    Connect {
        path: String,
        #[source]
        source: ConnectError,
    },
    #[error("failed to spawn private hub: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("private hub did not accept connections in time at {path}")]
    SpawnTimeout { path: String },
}

/// How the located hub came to be; a `PrivateHub` is killed when the guard
/// drops.
#[derive(Debug)]
pub enum HubProvenance {
    /// Started via `systemctl --user start buran-hub.service` during this
    /// locate call.
    SystemdHub,
    /// An already-running hub (explicit path, env, or state record).
    ExternalHub,
    /// Freshly spawned by this client; killed on drop.
    PrivateHub(Box<PrivateHubGuard>),
}

/// Default candidate socket: `$XDG_RUNTIME_DIR/buran/hub.sock`, else
/// `~/.local/state/buran/hub.sock`.
pub fn default_socket_path() -> PathBuf {
    if let Some(dir) = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|d| !d.is_empty())
    {
        return PathBuf::from(dir).join("buran").join("hub.sock");
    }
    state_dir().join("hub.sock")
}

/// Canonical state record path: `~/.local/state/buran/hub.json`.
pub fn state_record_path() -> PathBuf {
    state_dir().join("hub.json")
}

fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|d| !d.is_empty())
    {
        return PathBuf::from(dir).join("buran");
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local/state/buran")
}

fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// Locate a hub using default paths and the `BURAN_HUB_SOCKET` env override.
pub async fn locate(
    explicit: Option<&Path>,
) -> Result<(SocketConnection, HubProvenance), LocateError> {
    test_hooks::locate_with_env(state_record_path(), explicit, Env::default()).await
}

/// Resolve a hub socket PATH (not a connection): same precedence as
/// [`locate`] — explicit > env > live state record > systemd start >
/// private spawn — but the caller opens (and may re-open) the socket
/// itself (the `attach` bridge needs a raw framing socket, not the typed
/// [`SocketConnection`]). A [`HubProvenance::PrivateHub`] provenance keeps
/// the spawned hub alive for the caller.
pub async fn resolve_socket(
    explicit: Option<&Path>,
) -> Result<(PathBuf, HubProvenance), LocateError> {
    let record = state_record_path();
    // 1. Candidates: explicit > env > live state record.
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = explicit {
        candidates.push(p.to_path_buf());
    }
    if let Ok(p) = std::env::var("BURAN_HUB_SOCKET") {
        candidates.push(p.into());
    }
    if let Some(s) = record_socket_if_alive(&record) {
        candidates.push(s);
    }
    for path in &candidates {
        if SocketConnection::connect_unix(path).await.is_ok() {
            return Ok((path.clone(), HubProvenance::ExternalHub));
        }
    }
    // 2. systemd attempt, then re-check (same polling as `locate`).
    if try_systemd_start(&Env::default()).await {
        for path in &candidates {
            if SocketConnection::connect_unix(path).await.is_ok() {
                return Ok((path.clone(), HubProvenance::SystemdHub));
            }
        }
    }
    // 3. Private spawn on a fresh scratch socket.
    let tmp = tempfile::tempdir().map_err(LocateError::Spawn)?;
    let socket = tmp.path().join("hub.sock");
    let guard = spawn_private_hub(&socket, Some(tmp)).await?;
    if connect_polling(&socket).await.is_some() {
        return Ok((socket, HubProvenance::PrivateHub(Box::new(guard))));
    }
    Err(LocateError::SpawnTimeout {
        path: socket.display().to_string(),
    })
}

/// Injectable core (paths only): candidates are tried in order, then
/// systemd, then a private spawn.
pub async fn locate_with(
    record: PathBuf,
    explicit: Option<&Path>,
) -> Result<(SocketConnection, HubProvenance), LocateError> {
    test_hooks::locate_with_env(record, explicit, Env::default()).await
}

/// Test hooks: the real buran-hub binary does not exist until Task 4, so
/// these seams let tests drive the systemd and private-spawn paths with
/// stubs.
pub mod test_hooks {
    pub use super::Env;

    pub use super::record_socket_if_alive;

    /// The unit path `try_systemd_start` would gate on for `env`; exposed
    /// so the install test can pin install/locator path agreement.
    /// The unit path `try_systemd_start` would gate on for `env`; exposed
    /// so the install test can pin install/locator path agreement.
    pub fn systemd_unit_path(env: &Env) -> Option<PathBuf> {
        super::unit_path(env)
    }

    use super::*;

    /// Locate a hub with fully injected environment (systemd fake tests).
    pub async fn locate_with_env(
        record: PathBuf,
        explicit: Option<&Path>,
        env: Env,
    ) -> Result<(SocketConnection, HubProvenance), LocateError> {
        // 1. Candidates: explicit > env > live state record.
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(p) = explicit {
            candidates.push(p.to_path_buf());
        }
        if let Ok(p) = std::env::var("BURAN_HUB_SOCKET") {
            candidates.push(p.into());
        }
        if let Some(s) = record_socket_if_alive(&record) {
            candidates.push(s);
        }
        for path in &candidates {
            if let Ok(conn) = SocketConnection::connect_unix(path).await {
                return Ok((conn, HubProvenance::ExternalHub));
            }
        }
        // 2. systemd attempt, then re-check candidates. A freshly started
        // unit needs a moment to bind its socket, so poll briefly (brief:
        // up to 3 s) before giving up on the systemd branch.
        if try_systemd_start(&env).await {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            loop {
                for path in &candidates {
                    if let Ok(conn) = SocketConnection::connect_unix(path).await {
                        return Ok((conn, HubProvenance::SystemdHub));
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        // 3. Private spawn of our own hub on a fresh scratch socket.
        let tmp = tempfile::tempdir().map_err(LocateError::Spawn)?;
        let socket = tmp.path().join("hub.sock");
        let guard = spawn_private_hub(&socket, Some(tmp)).await?;
        match connect_polling(&socket).await {
            Some(conn) => Ok((conn, HubProvenance::PrivateHub(Box::new(guard)))),
            None => Err(LocateError::SpawnTimeout {
                path: socket.display().to_string(),
            }),
        }
    }

    /// Locate with the private-spawn binary overridden (any long-lived
    /// process, e.g. a stub script), so the spawn path is testable without
    /// the real hub binary. Socket arguments are prepended before `extra`.
    pub async fn spawn_with_override(
        _record: &Path,
        bin: &Path,
        extra: &[String],
    ) -> Result<(SocketConnection, HubProvenance), LocateError> {
        let tmp = tempfile::tempdir().map_err(LocateError::Spawn)?;
        let socket = tmp.path().join("hub.sock");
        let guard = spawn_private_hub_with(bin, extra, &socket, Some(tmp)).await?;
        match connect_polling(&socket).await {
            Some(conn) => Ok((conn, HubProvenance::PrivateHub(Box::new(guard)))),
            None => Err(LocateError::SpawnTimeout {
                path: socket.display().to_string(),
            }),
        }
    }
}

/// Read the state record and return its socket path only when the recorded
/// pid is alive; a dead pid (or unparseable record) is ignored.
pub fn record_socket_if_alive(record: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(record).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    if v["pid"].as_u64().is_some_and(pid_alive) {
        v["socket"].as_str().map(PathBuf::from)
    } else {
        None
    }
}

/// Signal-0 liveness probe without a libc dependency.
fn pid_alive(pid: u64) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Unit path the systemd gate uses: `unit_dir` override, else
/// XDG_CONFIG_HOME, else `$HOME/.config` — same order as
/// `buran_hub::install::config_root`.
pub(crate) fn unit_path(env: &Env) -> Option<PathBuf> {
    if let Some(dir) = &env.unit_dir {
        return Some(dir.join("buran-hub.service"));
    }
    let config = env.config_home.clone().or_else(|| {
        std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
    });
    if let Some(base) = config {
        return Some(base.join("systemd/user/buran-hub.service"));
    }
    env.home
        .clone()
        .or_else(home_dir)
        .map(|h| h.join(".config/systemd/user/buran-hub.service"))
}

/// Start the hub via systemd when the unit is installed and `systemctl`
/// exists on the (possibly injected) `PATH`. Any failure returns `false` so
/// the locator falls through to a private spawn; readiness is judged by the
/// caller's reconnect.
async fn try_systemd_start(env: &Env) -> bool {
    // Resolution order mirrors `buran_hub::install::config_root`
    // (XDG_CONFIG_HOME first, then $HOME/.config): the install gate and
    // the locate gate must look at the same file.
    let Some(unit) = unit_path(env) else {
        return false;
    };
    if !unit.exists() {
        return false;
    }
    // Resolve `systemctl` ourselves: std resolves the program with the
    // *parent's* PATH before env overrides apply, so prepending a fake
    // directory via `cmd.env("PATH", ...)` alone would never be picked up.
    let systemctl = match &env.path_prepend {
        Some(dir) => dir.join("systemctl"),
        None => PathBuf::from("systemctl"),
    };
    // Gate on the binary actually existing before invoking it (brief:
    // "systemctl on PATH" pre-check); keeps the no-systemd case cheap and
    // failure-free.
    match &env.path_prepend {
        Some(_) => {
            if !systemctl.exists() {
                return false;
            }
        }
        None => {
            if which_systemctl().is_none() {
                return false;
            }
        }
    }
    let mut cmd = Command::new(systemctl);
    if let Some(prepend) = &env.path_prepend {
        let new_path = std::env::var("PATH")
            .map(|p| format!("{}:{p}", prepend.display()))
            .unwrap_or_else(|_| prepend.display().to_string());
        cmd.env("PATH", new_path);
    }
    cmd.args(["--user", "start", "buran-hub.service"])
        .output()
        .await
        .is_ok_and(|out| out.status.success())
}

/// Look `systemctl` up on `PATH` (the brief's pre-check) without spawning.
fn which_systemctl() -> Option<PathBuf> {
    let path = std::env::var("PATH").ok()?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("systemctl"))
        .find(|p| p.is_file())
}

/// Spawn the real hub binary for a private session (resolved from the
/// current executable's directory, then `PATH`).
async fn spawn_private_hub(
    socket: &Path,
    tmp: Option<tempfile::TempDir>,
) -> Result<PrivateHubGuard, LocateError> {
    let bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("buran-hub")))
        .filter(|p| p.exists());
    let bin = bin.unwrap_or_else(|| PathBuf::from("buran-hub"));
    spawn_private_hub_with(&bin, &[], socket, tmp).await
}

/// Spawn a hub process and take ownership of its lifetime in the returned
/// guard. Invoked as `<bin> serve --socket <path>` plus any `extra`
/// arguments; test stubs parse the same shape.
async fn spawn_private_hub_with(
    bin: &Path,
    extra: &[String],
    socket: &Path,
    tmp: Option<tempfile::TempDir>,
) -> Result<PrivateHubGuard, LocateError> {
    let mut cmd = Command::new(bin);
    cmd.arg("serve");
    cmd.arg("--socket");
    cmd.arg(socket);
    cmd.args(extra);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::null());
    let child = cmd.spawn().map_err(LocateError::Spawn)?;
    Ok(PrivateHubGuard {
        child,
        socket: socket.to_path_buf(),
        _tmp: tmp,
    })
}

/// Poll `connect_unix` until the hub socket answers the dialect handshake.
async fn connect_polling(socket: &Path) -> Option<SocketConnection> {
    for _ in 0..10 {
        if let Ok(conn) = SocketConnection::connect_unix(socket).await {
            return Some(conn);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}

/// Keeps the privately spawned hub alive while held; kills it on drop.
#[derive(Debug)]
pub struct PrivateHubGuard {
    child: tokio::process::Child,
    socket: PathBuf,
    /// Scratch directory holding the socket; removed with the guard so no
    /// stale socket file outlives the hub.
    _tmp: Option<tempfile::TempDir>,
}

impl PrivateHubGuard {
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }
}

impl Drop for PrivateHubGuard {
    fn drop(&mut self) {
        // `start_kill` is async-safe: sends SIGKILL without awaiting.
        let _ = self.child.start_kill();
    }
}
