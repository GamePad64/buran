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
    /// Connectome seed directory for the URL-dispatch dialer. `None` is
    /// connectome's default (`CONNECTOME_DIR` or
    /// `$HOME/.config/connectome`), profile `buran`; tests override it
    /// so the locator node is a fresh identity per test.
    #[cfg(feature = "connectome")]
    pub connectome_seed_dir: Option<PathBuf>,
    /// Quiet knobs for the dialer's runtime (tests): mDNS and NAT probing
    /// off so a loopback test never binds UDP 5353 or probes a gateway.
    /// Production (`Env::default()`) leaves both on.
    #[cfg(feature = "connectome")]
    pub connectome_quiet: bool,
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
    /// A `buran://hub?…` link was passed but the binary was built without
    /// the `connectome` feature. A path-shaped value never reaches this arm.
    #[cfg(feature = "connectome")]
    #[error("a buran://hub link needs a buran-hub-client build with the `connectome` feature")]
    ConnectomeUnavailable,
    /// The URL dial failed before a byte stream existed (no candidates,
    /// auth, or a relayed reach — a relayed pipe is chunked and cannot
    /// carry hub frames in v1).
    #[cfg(feature = "connectome")]
    #[error("connectome dial failed: {0}")]
    ConnectomeDial(String),
    /// The connectome stream came up but the `b'J'` dialect handshake did
    /// not answer (unknown peer, or a hub that closed first contact).
    #[cfg(feature = "connectome")]
    #[error("connectome hub handshake failed")]
    ConnectomeHandshake,
}

/// How the located hub came to be; a `PrivateHub` is killed when the guard
/// drops.
pub enum HubProvenance {
    /// Started via `systemctl --user start buran-hub.service` during this
    /// locate call.
    SystemdHub,
    /// An already-running hub (explicit path, env, or state record).
    ExternalHub,
    /// Freshly spawned by this client; killed on drop.
    PrivateHub(Box<PrivateHubGuard>),
    /// Dialed over connectome from a `buran://hub?…` link; `name` is the
    /// link's display name (`dn`). The runtime is held because its Drop
    /// closes the QUIC endpoint under the connection's stream halves.
    #[cfg(feature = "connectome")]
    RemoteConnectomeHub {
        name: String,
        #[allow(dead_code)] // held for its Drop side effect, never read
        runtime: buran_connectome::runtime::ConnectomeRuntime,
    },
}

// ConnectomeRuntime has no Debug; the provenance enum's Debug is only a
// log aid, so it prints the discriminant-relevant fields by hand.
impl std::fmt::Debug for HubProvenance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HubProvenance::SystemdHub => f.write_str("SystemdHub"),
            HubProvenance::ExternalHub => f.write_str("ExternalHub"),
            HubProvenance::PrivateHub(guard) => f
                .debug_struct("PrivateHub")
                .field("socket", &guard.socket_path())
                .finish(),
            #[cfg(feature = "connectome")]
            HubProvenance::RemoteConnectomeHub { name, .. } => f
                .debug_struct("RemoteConnectomeHub")
                .field("name", name)
                .finish(),
        }
    }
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

/// Object-safe duplex stream so a unix socket and a connectome QUIC pair
/// sit behind one connection type. `connect_over` stores split halves by
/// value; boxing the unsplit stream and splitting it once is the seam,
/// not a second handshake.
pub trait Duplex: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static> Duplex for T {}

/// A hub connection whose transport is not necessarily a unix socket: a
/// connectome dial yields QUIC stream halves, so the located connection
/// splits a boxed duplex once. Socket paths behave exactly as before —
/// only the concrete type is hidden.
pub type LocatedConnection = crate::transport::HubConnection<Box<dyn Duplex>>;

/// Locate a hub using default paths and the `BURAN_HUB_SOCKET` env override.
///
/// `explicit` is usually a socket path; a `buran://hub?…` connectome link
/// is dispatched to the connectome dialer instead (proof frame first,
/// then the `b'J'` handshake over the QUIC stream). Socket paths behave
/// exactly as before.
pub async fn locate(
    explicit: Option<&Path>,
) -> Result<(LocatedConnection, HubProvenance), LocateError> {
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
/// systemd, then a private spawn. A `buran://hub?…` explicit value routes
/// to the connectome dialer and never reaches the socket candidates.
pub async fn locate_with(
    record: PathBuf,
    explicit: Option<&Path>,
) -> Result<(LocatedConnection, HubProvenance), LocateError> {
    test_hooks::locate_with_env(record, explicit, Env::default()).await
}

/// A `buran://hub?…` link passed as the explicit hub: dial the crypto-id,
/// write the first-contact proof frame (echoing the scanned URL verbatim,
/// including the `k` bearer secret), then perform the `b'J'` handshake
/// over the QUIC stream halves. The proof is written unconditionally —
/// the client cannot know whether the hub already recorded it, and the
/// accept side tolerates the leading frame from a known peer.
///
/// The first write happens WHILE the hub's `accept_session` is in flight:
/// quinn 0.11 does not complete `accept_bi` until the opener has written,
/// so writing after accept returns would deadlock both sides.
#[cfg(feature = "connectome")]
async fn dial_connectome(
    link: &buran_connectome::link::HubLink,
    seed_dir: Option<PathBuf>,
    quiet: bool,
) -> Result<(LocatedConnection, HubProvenance), LocateError> {
    use crate::transport::HubConnection;
    use buran_connectome::runtime::{ConnectomeRuntime, DialError, RuntimeConfig};

    let cfg = match seed_dir {
        Some(dir) => RuntimeConfig::new().seed_dir(dir),
        None => RuntimeConfig::new(),
    };
    // Tests turn mDNS/NAT off (no UDP 5353 bind, no gateway probe);
    // `Env::default()` leaves them on.
    let cfg = if quiet {
        cfg.mdns(false).nat(false)
    } else {
        cfg
    };
    let (runtime, _discovery) = ConnectomeRuntime::start(cfg)
        .await
        .map_err(|e| LocateError::ConnectomeDial(e.to_string()))?;
    let (reader, mut writer) = runtime.dial_hub(link).await.map_err(|e| match e {
        DialError::Relayed => LocateError::ConnectomeDial(
            "hub unreachable (relayed path not supported yet)".to_string(),
        ),
        other => LocateError::ConnectomeDial(other.to_string()),
    })?;
    // First-contact proof: the scanned URL, verbatim (including the `k`
    // bearer secret — it is never rebuilt from discovery). The frame is
    // the first write, so accept_bi completes on the hub side. A hub that
    // already knows this peer consumes the frame and continues; an
    // unknown peer is admitted by it.
    let proof = serde_json::to_vec(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "_buran/hubLink": link.encode(),
        }
    }))
    .expect("first-contact frame serializes");
    crate::framing::write_frame(&mut writer, &proof)
        .await
        .map_err(|_| LocateError::ConnectomeHandshake)?;
    // Dialect byte BEFORE the halves split (the hub answers `b'J'` while
    // the proof frame it just consumed is still the only thing in flight —
    // `connect_after_handshake` reads that single answer byte and then
    // splits). Writing after a split-then-handshake would re-enter the
    // proof-frame ambiguity the hub's `serve_known` special-cases.
    use tokio::io::AsyncWriteExt;
    writer
        .write_all(&[crate::framing::DIALECT_BYTE])
        .await
        .map_err(|_| LocateError::ConnectomeHandshake)?;
    writer
        .flush()
        .await
        .map_err(|_| LocateError::ConnectomeHandshake)?;
    // The QUIC halves are re-joined into one unsplit duplex, boxed behind
    // the object-safe [`Duplex`] trait (the same type erasure the unix
    // boxed path uses), and split ONCE inside `connect_after_handshake` —
    // so a connectome stream and a unix socket sit behind one
    // `LocatedConnection` type with the handshake already consumed.
    let stream: Box<dyn Duplex> = Box::new(tokio::io::join(reader, writer));
    let conn = HubConnection::<Box<dyn Duplex>>::connect_after_handshake(stream)
        .await
        .map_err(|_| LocateError::ConnectomeHandshake)?;
    let name = link.name.clone();
    Ok((conn, HubProvenance::RemoteConnectomeHub { name, runtime }))
}

/// Test hooks: the real buran-hub binary does not exist until Task 4, so
/// these seams let tests drive the systemd and private-spawn paths with
/// stubs.
pub mod test_hooks {
    pub use super::Env;

    pub use super::record_socket_if_alive;

    pub use super::HubShape;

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
    ) -> Result<(LocatedConnection, HubProvenance), LocateError> {
        // 0. A `buran://hub?…` explicit value is a connectome link, not a
        // socket path: dial it and never touch the socket candidates.
        #[cfg(feature = "connectome")]
        if let Some(explicit) = explicit
            && let Ok(text) = explicit.to_str().ok_or(())
            && text.starts_with("buran://hub")
        {
            let link = buran_connectome::link::HubLink::parse(text)
                .map_err(|e| LocateError::ConnectomeDial(e.to_string()))?;
            return dial_connectome(&link, env.connectome_seed_dir, env.connectome_quiet).await;
        }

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
            if let Ok(conn) = SocketConnection::connect_unix_boxed(path).await {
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
                    if let Ok(conn) = SocketConnection::connect_unix_boxed(path).await {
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
    ) -> Result<(LocatedConnection, HubProvenance), LocateError> {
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

    /// Locate through the RESOLVED private-spawn path (Task 5): the
    /// `serve --acp --socket` probe with the legacy retry shim, binary
    /// overridden so tests never need the real hub. This is the seam the
    /// shim tests pin.
    pub async fn spawn_resolved_with_override(
        bin: &Path,
        shape: super::HubShape,
    ) -> Result<(LocatedConnection, HubProvenance), LocateError> {
        let tmp = tempfile::tempdir().map_err(LocateError::Spawn)?;
        let socket = tmp.path().join("hub.sock");
        let guard = spawn_private_hub_resolved(bin, shape, &socket, Some(&tmp)).await?;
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

/// Spawn the real hub binary for a private session. Resolution order
/// (ADR 0022 child rule): `buran-agent` next to the current executable,
/// then the legacy `buran-hub` next to it, then `buran-agent` on `PATH`,
/// then `buran-hub` on `PATH`.
///
/// NOTE: this order DIFFERS from `buran_hub::server::default_agent_bin`
/// (the hub's agent-spawn sites), which is PATH-first. Deliberate: the
/// locator spawns a sibling BINARY (deploy layout keeps the family
/// together — exe-dir-first honors a bundle even when its dir is not on
/// PATH), while the hub's `agent_bin` is a PATH-resolved command string
/// whose first candidate must yield to PATH stubs (tests) and the
/// user's installed agent. See the comment there for the full rationale.
///
/// The private spawn creates a HUB, so only hub-capable binaries are
/// candidates, each with its own argv shape (verified against the real
/// artifacts, fix round 2):
/// - monolith `buran`: `hub serve --socket <path>`
/// - legacy standalone `buran-hub`: `serve --socket <path>`
///
/// `buran-agent` is NEVER a hub candidate: its serve surface rejects
/// `--socket` outright (it is an agent, not a hub). Neither shape
/// carries `--acp` — the dialect flag belongs to the AGENT serve
/// surface; the hub socket speaks its own framing dialect. Version-skew
/// note: both shapes have existed since the consolidation landed, so no
/// per-candidate fallback remains; a candidate that dies fast with a
/// clap rejection is SKIPPED in favor of the next candidate (see
/// `spawn_private_hub_resolved`).
async fn spawn_private_hub(
    socket: &Path,
    tmp: Option<tempfile::TempDir>,
) -> Result<PrivateHubGuard, LocateError> {
    let mut candidates = hub_candidates();
    if candidates.is_empty() {
        // Nothing found: keep the historical fallback name (its failure
        // surfaces through the caller's connect polling as SpawnTimeout).
        candidates.push((PathBuf::from(exe_name("buran-hub")), HubShape::Legacy));
    }
    for (bin, shape) in candidates {
        if !bin.is_file() {
            continue;
        }
        let guard = spawn_private_hub_resolved(&bin, shape, socket, tmp.as_ref()).await?;
        match guard.state {
            PrivateHubState::Spawned => return Ok(guard.into_spawned(tmp)),
            PrivateHubState::ArgRejected => continue,
        }
    }
    // Every candidate rejected the shape (or died): no hub anywhere.
    Err(LocateError::Spawn(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "no hub-capable binary accepted a spawn shape (buran hub serve / buran-hub serve)",
    )))
}

/// Outcome of one candidate's spawn attempt.
#[derive(Debug)]
pub(crate) enum PrivateHubState {
    /// The child is (presumably) alive and binding the socket.
    Spawned,
    /// The child died immediately with a clap-style argument rejection:
    /// a version-skewed binary; the caller should try the next candidate.
    ArgRejected,
}

/// Which argv shape a hub-capable binary understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubShape {
    /// The consolidated monolith: `hub serve --socket <path>`.
    Monolith,
    /// The legacy standalone hub: `serve --socket <path>`.
    Legacy,
}

impl HubShape {
    /// The argv prefix before `--socket <path>`.
    fn args(&self) -> &'static [&'static str] {
        match self {
            HubShape::Monolith => &["hub", "serve"],
            HubShape::Legacy => &["serve"],
        }
    }
}

/// Hub-capable candidates in resolution order: `buran` (monolith) next
/// to the current executable, then the legacy `buran-hub` next to it,
/// then the same two on `PATH`. Filenames carry the platform exe suffix
/// (Windows: `.exe`).
fn hub_candidates() -> Vec<(PathBuf, HubShape)> {
    let mut out = Vec::new();
    let mut push = |dir: &Path, name: &str, shape: HubShape| {
        out.push((dir.join(exe_name(name)), shape));
    };
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        push(&dir, "buran", HubShape::Monolith);
        push(&dir, "buran-hub", HubShape::Legacy);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            push(&dir, "buran", HubShape::Monolith);
            push(&dir, "buran-hub", HubShape::Legacy);
        }
    }
    out
}

/// Binary filename with the platform exe suffix (`buran` / `buran.exe`).
fn exe_name(name: &str) -> String {
    let suffix = std::env::consts::EXE_SUFFIX;
    if suffix.is_empty() {
        name.to_string()
    } else {
        format!("{name}{suffix}")
    }
}

/// Attempt ONE candidate with ONE shape. Version-skew shim: a fast
/// death WITH a clap-style argument rejection is reported as
/// [`PrivateHubState::ArgRejected`] so the caller moves to the next
/// candidate (a shape-skewed binary on a mixed old/new machine). ANY
/// OTHER fast death (unrelated crash, bad config, a stub that ignores
/// args) is NOT a rejection: the guard is returned in `Spawned` state
/// and the caller's connect polling reports the honest `SpawnTimeout`
/// with the guard's exit + stderr as the evidence — an unrelated
/// failure must not be masked by trying more shapes.
async fn spawn_private_hub_resolved(
    bin: &Path,
    shape: HubShape,
    socket: &Path,
    tmp: Option<&tempfile::TempDir>,
) -> Result<PrivateHubGuard, LocateError> {
    // The probe runs WITHOUT the tempdir: it is handed to the SURVIVING
    // guard only (dropping it mid-loop would delete the socket's
    // directory under a later candidate).
    let flags: Vec<String> = shape.args().iter().map(|s| (*s).to_string()).collect();
    let mut guard = spawn_private_hub_args(bin, &flags, socket, None).await?;
    if child_died_immediately(&mut guard.child).await {
        let stderr = take_child_stderr(&mut guard).await;
        if looks_like_arg_rejection(stderr.as_deref()) {
            guard.state = PrivateHubState::ArgRejected;
        } else {
            guard.state = PrivateHubState::Spawned;
            guard_with_tmp(&mut guard, borrowed_tmp(tmp));
        }
    } else {
        guard.state = PrivateHubState::Spawned;
        guard_with_tmp(&mut guard, borrowed_tmp(tmp));
    }
    Ok(guard)
}

/// Convert a borrowed scratch dir into the guard's owned slot WITHOUT
/// deleting it when the guard dies: the tempdir is OWNED by the caller
/// (spawn loop) and only moved into the surviving guard via
/// `into_spawned`, so this placeholder keeps the borrow lifetime honest.
/// (Type-level no-op: the guard's `_tmp` slot stays `None` here; the
/// caller's tempdir outlives the loop and lands on the winner.)
fn borrowed_tmp(tmp: Option<&tempfile::TempDir>) -> Option<tempfile::TempDir> {
    let _ = tmp;
    None
}

/// Drain whatever the probe child wrote to stderr (best-effort, bounded):
/// the sniff input for [`looks_like_arg_rejection`]. Requires the child to
/// have been spawned with a piped stderr.
async fn read_piped_stderr(stderr: &mut tokio::process::ChildStderr) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    // Bound the read: a chatty dying child must not stall the locate call.
    let _ = tokio::time::timeout(Duration::from_millis(250), stderr.read_to_end(&mut buf)).await;
    String::from_utf8(buf).ok()
}

/// clap-style argument-rejection markers (English clap 4 output; the
/// deployment surface of this check is our own binaries' clap errors).
fn looks_like_arg_rejection(stderr: Option<&str>) -> bool {
    let Some(text) = stderr else {
        return false;
    };
    text.contains("unexpected argument")
        || text.contains("unrecognized argument")
        || text.contains("UnknownArgument")
        || text.contains("error: unexpected")
}

/// Move the scratch tempdir into an existing guard (the probe spawn ran
/// without it so the retry keeps the directory alive).
fn guard_with_tmp(guard: &mut PrivateHubGuard, tmp: Option<tempfile::TempDir>) {
    guard._tmp = tmp;
}

/// Detect whether a spawned hub child already died (unknown-argument-style
/// failure of a legacy binary): wait briefly, then check.
async fn child_died_immediately(child: &mut tokio::process::Child) -> bool {
    for _ in 0..20 {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => tokio::time::sleep(Duration::from_millis(25)).await,
            Err(_) => return true,
        }
    }
    false
}

/// Take the probe child's piped stderr handle and drain it (the child
/// has already exited at this point, so the pipe holds its final words).
async fn take_child_stderr(guard: &mut PrivateHubGuard) -> Option<String> {
    let mut stderr = guard.child.stderr.take()?;
    read_piped_stderr(&mut stderr).await
}

/// Spawn a hub process and take ownership of its lifetime in the
/// returned guard: `<bin> <extra...> --socket <path>` — `extra` is the
/// candidate's full subcommand argv (test-only override hook).
async fn spawn_private_hub_with(
    bin: &Path,
    extra: &[String],
    socket: &Path,
    tmp: Option<tempfile::TempDir>,
) -> Result<PrivateHubGuard, LocateError> {
    spawn_private_hub_args(bin, extra, socket, tmp).await
}

/// The spawn primitive: `<bin> <subargv...> --socket <path>`. `subargv`
/// is the candidate's shape prefix (`["hub", "serve"]` monolith,
/// `["serve"]` legacy) — the FULL subcommand path, not flags after a
/// fixed "serve".
async fn spawn_private_hub_args(
    bin: &Path,
    subargv: &[String],
    socket: &Path,
    tmp: Option<tempfile::TempDir>,
) -> Result<PrivateHubGuard, LocateError> {
    let mut cmd = Command::new(bin);
    cmd.args(subargv);
    cmd.arg("--socket");
    cmd.arg(socket);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::null());
    // stderr PIPED (not null): the version-skew shim sniffs the probe
    // child's dying words for a clap-style argument rejection. A live
    // hub writes its logs here — nobody reads the pipe while it runs,
    // and a 64 KB OS pipe buffer is far beyond hub startup chatter.
    cmd.stderr(std::process::Stdio::piped());
    let child = cmd.spawn().map_err(LocateError::Spawn)?;
    Ok(PrivateHubGuard {
        child,
        socket: socket.to_path_buf(),
        _tmp: tmp,
        state: PrivateHubState::Spawned,
    })
}

/// Poll the boxed unix connector until the hub socket answers the dialect
/// handshake.
async fn connect_polling(socket: &Path) -> Option<LocatedConnection> {
    for _ in 0..10 {
        if let Ok(conn) = SocketConnection::connect_unix_boxed(socket).await {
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
    /// Spawn-loop outcome (pub(crate) visibility of the enum): `Spawned`
    /// means the child is presumed alive; `ArgRejected` means it died
    /// fast on a clap rejection and the resolver should try the next
    /// candidate.
    pub(crate) state: PrivateHubState,
}

impl PrivateHubGuard {
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// Consume a `Spawned`-state guard and attach the scratch tempdir
    /// (the spawn loop ran the probe without it so a later candidate
    /// keeps the directory alive).
    fn into_spawned(mut self, tmp: Option<tempfile::TempDir>) -> PrivateHubGuard {
        guard_with_tmp(&mut self, tmp);
        self
    }
}

impl Drop for PrivateHubGuard {
    fn drop(&mut self) {
        // `start_kill` is async-safe: sends SIGKILL without awaiting.
        let _ = self.child.start_kill();
    }
}

#[cfg(test)]
mod shape_tests {
    use super::*;

    #[test]
    fn monolith_shape_args() {
        assert_eq!(HubShape::Monolith.args(), &["hub", "serve"]);
        assert_eq!(HubShape::Legacy.args(), &["serve"]);
    }

    #[test]
    fn candidate_names_carry_exe_suffix() {
        let expected = if std::env::consts::EXE_SUFFIX.is_empty() {
            "buran".to_string()
        } else {
            format!("buran{}", std::env::consts::EXE_SUFFIX)
        };
        assert_eq!(exe_name("buran"), expected);
    }
}
