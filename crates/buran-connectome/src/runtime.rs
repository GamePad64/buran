//! Hybrid discovery runtime and the hub dial/accept client.
//!
//! Discovery is connectome's `Mode::Auto`: attach when a daemon answers
//! the IPC probe, embed otherwise. The probe is not an argument —
//! `Runtime::build` calls `attach::default_base()` (`CONNECTOME_DIR`,
//! else `$HOME/.config/connectome`). The QUIC endpoint is always ours.
//! Attach only moves publish/lookup; dial and accept stay on this
//! process's socket, because the daemon's accept loop is not ours to
//! share (one `accept_bi` owner).
//!
//! Seed location, measured against connectome (2026-12-02):
//! `Profile::create(name, dir)` writes `{dir}/{name}.key` through
//! `seedfile::generate_at`, which opens with mode `0o600`.
//! `Profile::load` refuses any other mode. connectomed's first run uses
//! the same directory as `attach::default_base()` and the profile name
//! from its config (README: `"default"`). Buran uses that directory and
//! the profile name `buran`, so a running connectomed and an embedded
//! buran are different nodes (two processes cannot share one seed and
//! one UDP socket). `RuntimeConfig::seed_dir` overrides the directory
//! for tests; `None` is the connectome default.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use connectome_crypto::hashcite::HashCite;
use connectome_node::dial::DialOutcome;
use connectome_node::endpoint::ProfileRuntime;
use connectome_node::events::{Bus, NodeEvent};
use connectome_node::profile::Profile;
use connectome_runtime::config::{Mode, NatMode};
use connectome_runtime::runtime::{BuildError, Runtime};
use connectome_session::cert::SessionError;
use connectome_session::session::SessionHandle;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;

use crate::link::HubLink;

/// Where the seed lives and which discovery backends to run.
///
/// `Mode` is not a field: start always builds `Mode::Auto`. Backends that
/// would take `accept_bi` (the DHT/PX demuxer) are forced off inside
/// `start` — see the comment there. They are not knobs.
#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    seed_dir: Option<PathBuf>,
    mdns: bool,
    px_secs: u64,
    nat: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            seed_dir: None,
            mdns: true,
            px_secs: 5,
            nat: true,
        }
    }
}

impl RuntimeConfig {
    /// Discoverable node: mDNS on, PX refresh every 5s, NAT auto.
    /// The seed dir is connectome's (`CONNECTOME_DIR` or
    /// `$HOME/.config/connectome`); the profile name is `buran`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Write or load `{dir}/{profile}.seed` here instead of connectome's
    /// default directory. The Auto probe still uses `CONNECTOME_DIR`.
    #[must_use]
    pub fn seed_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.seed_dir = Some(dir.into());
        self
    }

    /// Link-local mDNS. Off in tests so they do not bind UDP 5353.
    #[must_use]
    pub fn mdns(mut self, on: bool) -> Self {
        self.mdns = on;
        self
    }

    /// PX refresh period in seconds. `0` does not spawn the requester.
    /// The responder stays off either way: this process owns `accept_bi`.
    #[must_use]
    pub fn px_secs(mut self, secs: u64) -> Self {
        self.px_secs = secs;
        self
    }

    /// When true, probe PCP, then NAT-PMP, then UPnP. Tests pass false
    /// so a missing gateway cannot stall shutdown.
    #[must_use]
    pub fn nat(mut self, on: bool) -> Self {
        self.nat = on;
        self
    }
}

/// Why `start` did not produce a runtime.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RuntimeError {
    /// The seed directory or file could not be created or loaded.
    /// `Profile::load` also returns this when the file is not mode 0600.
    #[error("seed file: {0}")]
    Seed(#[source] std::io::Error),
    /// The QUIC listen socket could not be bound.
    #[error("endpoint bind: {0}")]
    Bind(#[source] std::io::Error),
    /// `Runtime::build` refused (origin bind, malformed cache, attach).
    /// Auto does not surface a missing daemon here — that is the embed
    /// fallback, reported by [`DiscoveryHandle::mode`].
    #[error("discovery runtime: {0}")]
    Build(String),
    /// The discovery handle could not answer `status`.
    #[error("discovery status: {0}")]
    Status(String),
}

impl From<BuildError> for RuntimeError {
    fn from(e: BuildError) -> Self {
        RuntimeError::Build(e.to_string())
    }
}

/// Why a hub dial did not yield a byte stream.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DialError {
    /// No address hint on the link and the discovery cache has no live
    /// announce for that crypto-id.
    #[error("no candidates")]
    NoCandidates,
    /// Every candidate path failed.
    #[error("all candidates failed")]
    AllFailed,
    /// The peer that answered was not the crypto-id in the link.
    #[error("auth failed")]
    Auth,
    /// `v4` or `v6` was set but is not a numeric `SocketAddr`. Hints are
    /// not resolved: a hostname belongs to discovery, not the instant path.
    #[error("address hint {0:?} is not a socket address")]
    BadHint(String),
    /// `HubLink::crypto_id` is 34 bytes but not a connectome cite.
    #[error("crypto-id is not a connectome cite")]
    BadCryptoId,
    /// Dial reached the peer only through a relay splice. A relayed pipe
    /// is chunked, not a byte stream, so it cannot carry a hub frame.
    #[error("relayed dial cannot carry a hub byte stream")]
    Relayed,
    /// Underlying dial or lookup failure. The string is the source's
    /// `Display`; the seed is never part of it.
    #[error("{0}")]
    Io(String),
}

/// Why an inbound hub session did not yield a byte stream.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AcceptError {
    /// The accept loop ended (the runtime was shut down).
    #[error("accept loop ended")]
    Closed,
    /// `PeerUp` fired but the session was already gone.
    #[error("session disappeared before the stream was accepted")]
    SessionGone,
    /// The peer closed the connection before opening a stream.
    #[error("peer closed before opening a stream: {0}")]
    Stream(String),
}

/// Clonable discovery front door. Answers after the QUIC endpoint is up.
/// `mode` is the resolved Auto choice (`"embed"` or `"attach"`), never
/// the requested `"auto"`.
#[derive(Clone)]
pub struct DiscoveryHandle {
    inner: connectome_runtime::runtime::Handle,
}

impl DiscoveryHandle {
    /// `"embed"` when no daemon answered the IPC probe, `"attach"` when
    /// one did. The future is `Send`.
    pub async fn mode(&self) -> Result<&'static str, RuntimeError> {
        self.inner
            .status()
            .await
            .map(|s| s.mode)
            .map_err(RuntimeError::Status)
    }
}

struct Inner {
    rt: Arc<ProfileRuntime>,
    discovery: connectome_runtime::runtime::Handle,
    /// Held so the publisher's stop sender stays open. Dropping it
    /// without `Runtime::stop` makes `changed()` return immediately and
    /// the publisher busy-loops (it only breaks on the stop word).
    runtime: std::sync::Mutex<Option<Runtime>>,
    /// `PeerUp` from the accept loop, in arrival order. The dial path
    /// publishes on a different bus, so an outbound dial does not wake
    /// [`ConnectomeRuntime::accept_session`].
    incoming: Mutex<tokio::sync::mpsc::UnboundedReceiver<HashCite>>,
}

/// One node: a connectome profile, a QUIC endpoint, and a discovery
/// runtime in `Mode::Auto`.
///
/// `dial_hub` and `accept_session` take `&self` and are `Send`. Neither
/// holds a `std` mutex across an await.
pub struct ConnectomeRuntime {
    inner: Arc<Inner>,
}

impl ConnectomeRuntime {
    /// Load or create the seed, bind an ephemeral QUIC port, and build
    /// the discovery runtime in `Mode::Auto`.
    ///
    /// The future is `Send`. Call it on a multi-thread tokio runtime:
    /// connectome's origin bind uses `block_in_place`, and even with no
    /// origin the publisher is a spawned task.
    pub async fn start(cfg: RuntimeConfig) -> Result<(Self, DiscoveryHandle), RuntimeError> {
        let seed_dir = cfg
            .seed_dir
            .clone()
            .unwrap_or_else(connectome_runtime::attach::default_base);
        std::fs::create_dir_all(&seed_dir).map_err(RuntimeError::Seed)?;
        // No logging of the profile or the seed bytes. `Profile`'s Debug
        // redacts the key, and the file mode is the access control —
        // a log line would copy the secret out of the 0600 file.
        let profile = load_or_create(PROFILE_NAME, &seed_dir)?;
        let rt = Arc::new(ProfileRuntime::bind(profile, 0).map_err(RuntimeError::Bind)?);

        // `px_responder` and `dht` stay false. connectome's demuxer is the
        // `accept_bi` owner for those verbs and drops any stream whose
        // first tag it does not know. A hub frame is length-prefixed
        // JSON, not a PX/DHT tag, so the demuxer would consume it and the
        // dialer would hang. Measured in `backends/demux.rs` (2026-12-02).
        let rt_cfg = connectome_runtime::config::RuntimeConfig {
            mode: Mode::Auto,
            mdns: cfg.mdns,
            px_secs: cfg.px_secs,
            px_responder: false,
            dht: false,
            nat: if cfg.nat { NatMode::Auto } else { NatMode::Off },
            ..connectome_runtime::config::RuntimeConfig::with_defaults()
        };
        let (runtime, handle) = Runtime::build(rt_cfg, Arc::clone(&rt))?;

        let mut bus = Bus::new(16);
        let mut bus_rx = bus.subscribe();
        let bus = Arc::new(bus);
        rt.spawn_accept_loop(&bus);

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(ev) = bus_rx.recv().await {
                if let NodeEvent::PeerUp(id) = ev {
                    let _ = tx.send(id);
                }
            }
        });
        // Let the accept task park on `endpoint.accept` before the caller
        // dials. A dial that wins the race is still queued by quinn; this
        // only avoids a wasted first attempt against a not-yet-listening
        // task. The socket itself is already bound.
        tokio::task::yield_now().await;

        let inner = Arc::new(Inner {
            rt,
            discovery: handle.clone(),
            runtime: std::sync::Mutex::new(Some(runtime)),
            incoming: Mutex::new(rx),
        });
        Ok((
            ConnectomeRuntime { inner },
            DiscoveryHandle { inner: handle },
        ))
    }

    /// This node's 34-byte crypto-id, the `i` parameter of a [`HubLink`].
    pub fn crypto_id(&self) -> [u8; 34] {
        wire_id(&self.inner.rt.crypto_id())
    }

    /// The UDP socket's bound address. A port of 0 is rewritten by the
    /// kernel; the IP may be unspecified (`0.0.0.0`). A dial hint must
    /// use a concrete address — the caller substitutes loopback.
    pub fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        self.inner.rt.local_addr()
    }

    /// Sign this node's own announce into the local discovery cache.
    ///
    /// The record is the crypto-id and the bound address. It does not
    /// take a [`HubLink`]: the link's bearer secret must not be copied
    /// into a discovery record, and `Announce` has no field that could
    /// hold one. The runtime publisher refreshes the same record at
    /// ttl/2.1. This call makes it exist before that task's first tick.
    pub async fn publish_announce(&self) -> Result<(), RuntimeError> {
        let bound = self.local_addr().map_err(RuntimeError::Bind)?;
        let concrete = if bound.ip().is_unspecified() {
            std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, bound.port()))
        } else {
            bound
        };
        // Empty sinks: the background publisher owns dsrv/DHT fan-out.
        // This insert is the local-cache half, which is what a same-process
        // lookup reads. Roles come from the runtime defaults so we do not
        // take a direct connectome-discovery dependency just to name them.
        let roles = connectome_runtime::config::RuntimeConfig::with_defaults().roles;
        let _record = connectome_runtime::publisher::publish_round(
            &self.inner.rt,
            &connectome_runtime::publisher::PublishSinks::default(),
            vec![concrete],
            roles,
            3600,
            connectome_node::runtime::now_secs(),
            Vec::new(),
        )
        .await;
        Ok(())
    }

    /// Dial the hub named by `link`.
    ///
    /// A `v4` or `v6` hint is an instant QUIC connect to that numeric
    /// address (v4 first, then v6). No hint falls through to discovery:
    /// `Handle::lookup`, then `ProfileRuntime::dial`. Lookup results are
    /// copied into the local cache first — in attach mode lookup rode
    /// the daemon, and `dial` only reads the local cache.
    ///
    /// The pair is `(reader, writer)`. `SessionHandle::open_stream`
    /// returns `(writer, reader)`; callers of
    /// [`crate::transport::bridge_stream`] must swap again, and callers
    /// of `RawSocket::from_io` / `HubConnection::connect_over` must not.
    ///
    /// The first write on the returned writer must happen while the peer
    /// is inside [`Self::accept_session`]. quinn does not tell the peer a
    /// bidirectional stream exists until the opener writes (quinn 0.11
    /// `Connection::accept_bi` docs). Waiting for accept to return before
    /// writing deadlocks both sides. The future is `Send`. The halves do
    /// not borrow `self` (`use<>`): they own the QUIC connection.
    pub async fn dial_hub(
        &self,
        link: &HubLink,
    ) -> Result<
        (
            impl AsyncRead + Send + Unpin + use<>,
            impl AsyncWrite + Send + Unpin + use<>,
        ),
        DialError,
    > {
        let id = cite_of(&link.crypto_id)?;
        let handle = if let Some(addrs) = hint_addrs(link)? {
            let handle = connectome_session::session::connect(
                self.inner.rt.endpoint(),
                id.clone(),
                addrs,
                &self.inner.rt.profile.secret,
            )
            .await
            .map_err(map_session)?;
            if handle.peer != id {
                return Err(DialError::Auth);
            }
            handle
        } else {
            self.dial_by_id(&id).await?
        };
        // `open_stream` is `open_bi` plus an expect, and its `impl Trait`
        // captures `&SessionHandle` under edition 2024 — the halves cannot
        // be returned. `open_bi` on a cloned connection is the same pair
        // (writer, reader) and owns the connection. Hub sockets take
        // (reader, writer).
        let conn = handle.connection().clone();
        let (writer, reader) = conn
            .open_bi()
            .await
            .map_err(|e| DialError::Io(e.to_string()))?;
        Ok((reader, writer))
    }

    /// Wait for the next authenticated inbound session and accept the
    /// peer's hub stream.
    ///
    /// Returns `(peer crypto-id, (reader, writer))` — the same half
    /// order as [`Self::dial_hub`]. `SessionHandle::accept_stream` drops
    /// the writer half, so this uses `accept_bi` on the connection
    /// instead. The future is `Send`. The halves do not borrow `self`.
    ///
    /// quinn 0.11 does not complete `accept_bi` until the dialer has written its first byte, so awaiting this and only then reading deadlocks both sides.
    pub async fn accept_session(
        &self,
    ) -> Result<
        (
            [u8; 34],
            (
                impl AsyncRead + Send + Unpin + use<>,
                impl AsyncWrite + Send + Unpin + use<>,
            ),
        ),
        AcceptError,
    > {
        let peer = {
            let mut rx = self.inner.incoming.lock().await;
            rx.recv().await.ok_or(AcceptError::Closed)?
        };
        let handle = self
            .inner
            .rt
            .session_get(&peer)
            .ok_or(AcceptError::SessionGone)?;
        let conn = handle.connection().clone();
        let (writer, reader) = conn
            .accept_bi()
            .await
            .map_err(|e| AcceptError::Stream(e.to_string()))?;
        Ok((wire_id(&peer), (reader, writer)))
    }

    async fn dial_by_id(&self, id: &HashCite) -> Result<SessionHandle, DialError> {
        let now = connectome_node::runtime::now_secs();
        let hits = self
            .inner
            .discovery
            .lookup(id, now)
            .await
            .map_err(DialError::Io)?;
        {
            let mut cache = self.inner.rt.profile.cache.lock().expect("cache lock");
            for (ann, source) in hits {
                // A refused insert (expired, malformed) just means dial
                // will not see that record. The next candidate, or
                // `NoCandidates`, is the honest outcome.
                let _ = cache.insert(ann, source, now);
            }
        }
        // Separate bus: `dial` publishes PeerUp for the outbound session.
        // The accept forwarder must not treat our own dial as an inbound.
        let bus = Arc::new(Bus::new(4));
        match self.inner.rt.dial(id, &bus).await {
            Ok(DialOutcome::Direct(handle)) => Ok(*handle),
            Ok(DialOutcome::Relayed(_)) => Err(DialError::Relayed),
            Err(e) => Err(map_node_dial(e)),
        }
    }
}

impl Drop for ConnectomeRuntime {
    fn drop(&mut self) {
        // Only the last owner shuts the node down. Clones (there are
        // none today) would otherwise close the socket under a live dial.
        let Some(inner) = Arc::get_mut(&mut self.inner) else {
            return;
        };
        let runtime = inner
            .runtime
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        // `0u32` is an application close code. The accept loop ends when
        // the endpoint closes; without this the task holds an endpoint
        // clone and never observes our drop.
        inner.rt.endpoint().close(0u32.into(), b"shutdown");
        let Some(runtime) = runtime else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                runtime.stop().await;
            });
        } else {
            // No runtime to drive `stop`. Forgetting the sender keeps the
            // publisher from busy-looping on a closed watch; the process
            // is going away anyway.
            std::mem::forget(runtime);
        }
    }
}

/// Not `"default"`: that name is connectomed's. Sharing the file would
/// share the crypto-id, so a running daemon and an embedded buran would
/// be the same node.
const PROFILE_NAME: &str = "buran";

fn load_or_create(name: &str, dir: &Path) -> Result<Profile, RuntimeError> {
    // connectome-node's Profile stores `{dir}/{name}.key` (see its load /
    // create) — the `.seed` extension in the doc comments above predates
    // that rename. Existence must be probed on the SAME path Profile uses,
    // otherwise the second start on an existing identity goes down the
    // create path and fails `create_new` with File-exists.
    let path = dir.join(format!("{name}.key"));
    if path.exists() {
        Profile::load(name, dir).map_err(RuntimeError::Seed)
    } else {
        Profile::create(name, dir).map_err(RuntimeError::Seed)
    }
}

/// SHA-256 cites encode to 34 bytes (spec §3.1). A profile crypto-id is
/// always that cite; a different length is a connectome invariant break,
/// not a dial failure we can recover from.
fn wire_id(id: &HashCite) -> [u8; 34] {
    let mut out = [0u8; 34];
    let n = id
        .encode(&mut out)
        .expect("profile crypto-id encodes into 34 bytes");
    assert_eq!(n, out.len(), "profile crypto-id wire length");
    out
}

fn cite_of(bytes: &[u8; 34]) -> Result<HashCite, DialError> {
    let (id, n) = HashCite::decode(bytes).map_err(|_| DialError::BadCryptoId)?;
    if n != bytes.len() {
        return Err(DialError::BadCryptoId);
    }
    Ok(id)
}

fn hint_addrs(link: &HubLink) -> Result<Option<Vec<std::net::SocketAddr>>, DialError> {
    if link.v4.is_none() && link.v6.is_none() {
        return Ok(None);
    }
    let mut addrs = Vec::new();
    if let Some(v4) = &link.v4 {
        addrs.push(parse_hint(v4)?);
    }
    if let Some(v6) = &link.v6 {
        addrs.push(parse_hint(v6)?);
    }
    Ok(Some(addrs))
}

fn parse_hint(s: &str) -> Result<std::net::SocketAddr, DialError> {
    s.parse().map_err(|_| DialError::BadHint(s.to_owned()))
}

fn map_session(e: SessionError) -> DialError {
    match e {
        SessionError::Auth | SessionError::Bind => DialError::Auth,
        other => DialError::Io(other.to_string()),
    }
}

fn map_node_dial(e: connectome_node::dial::DialError) -> DialError {
    use connectome_node::dial::DialError as NodeDial;
    match e {
        NodeDial::NoCandidates => DialError::NoCandidates,
        NodeDial::AllFailed => DialError::AllFailed,
        NodeDial::Auth => DialError::Auth,
        NodeDial::Io(s) => DialError::Io(s),
    }
}
