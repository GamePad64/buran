//! Hub server: unix-socket accept loop speaking the length-delimited JSON
//! dialect from Task 2 (`buran_hub_client::framing`).
//!
//! TRANSPORT RULING (documented per the Task 4 brief): we do NOT use
//! `agent-client-protocol-http`'s axum server socket here — the v1 hub
//! dialect is length-delimited JSON over a unix socket, and the client
//! side (`buran_hub_client::transport::HubConnection`) already speaks
//! exactly that. Reusing `framing::{read_frame, write_frame}` keeps both
//! ends on one codec, so the axum HTTP stack would add a transport the
//! client never speaks. `agent-client-protocol`'s server-side traits sit
//! on stdio/HTTP line transports and cannot wrap a `UnixStream` framed
//! this way either; hence a hand-rolled dispatch table over the FIXED
//! method list, mirroring `HubRequest::method()` names on the wire.

use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::Mutex;

use agent_client_protocol::v1::schema::{ContentBlock, PromptResponse};
use buran_hub_client::framing;

use crate::registry::{RegistryHandle, SessionEntry, SessionState};
use crate::session_mux::AgentLink;
use crate::state_file;
use crate::state_file::now_millis;

/// Resurrected agents awaiting `SessionMux::load`'s attach step. The
/// loader runs inside a closure the mux owns, so it cannot call
/// `mux.attach` directly; the hand-off is this global take-once slot,
/// drained by `load` right after the loader returns. Keyed by session
/// id; the slot is the last-writer-wins merge point for two concurrent
/// loads of the same id (both children attach the same transcript; the
/// earlier child is superseded, and its `ChildGuard` kills it when the
/// mux drops its link).
static PENDING_LINKS: std::sync::LazyLock<StdMutex<HashMap<String, Arc<dyn AgentLink>>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

/// Take the agent link a successful loader parked for `session_id`
/// (take-once: a second resurrection of the same id cannot steal it).
pub fn take_pending_agent(session_id: &str) -> Option<Arc<dyn AgentLink>> {
    PENDING_LINKS
        .lock()
        .expect("pending links lock")
        .remove(session_id)
}

/// The mux clone the loader's spawn path uses for the B1 inbound-request
/// handlers. `HubState::new` builds the loader closure before the mux is
/// Arc'd, so the Arc is parked here once and taken per spawn. A `None`
/// (before the slot is set) degrades the inbound-request handlers to
/// honest errors rather than a panic.
static MUX_LOADER_SLOT: StdMutex<Option<Arc<crate::session_mux::SessionMux>>> = StdMutex::new(None);

fn set_mux_loader_slot(mux: Arc<crate::session_mux::SessionMux>) {
    *MUX_LOADER_SLOT.lock().expect("mux slot lock") = Some(mux);
}

fn take_mux_loader_slot() -> crate::session_mux::SessionMux {
    let arc = MUX_LOADER_SLOT
        .lock()
        .expect("mux loader slot set at HubState::new")
        .clone()
        .expect("mux loader slot set at HubState::new");
    (*arc).clone()
}

/// Resolves a fork SOURCE to a registry entry: a hub id reads the
/// registry directly; a bare transcript id synthesizes the entry from
/// the store head (the same store-fallback rule the resume loader
/// follows, ADR 0020 — any session on disk is forkable).
async fn resolve_fork_source(
    registry: &RegistryHandle,
    store_root: &std::path::Path,
    source: &str,
) -> Result<crate::registry::SessionEntry, String> {
    if let Some(entry) = registry.get(source).await {
        return Ok(entry);
    }
    let head = buran_core::store::Store::new(store_root)
        .head(source)
        .map_err(|_| format!("no registry entry or transcript for fork source '{source}'"))?;
    Ok(crate::registry::SessionEntry {
        id: source.to_string(),
        store_id: Some(source.to_string()),
        subagent_of: None,
        cwd: head.cwd.to_string_lossy().into_owned(),
        agent_bin: crate::server::default_agent_bin(),
        state: crate::registry::SessionState::Dead {
            reason: "fork source (store row)".to_string(),
        },
    })
}

/// Server state shared across connection tasks.
#[derive(Clone)]
pub struct HubState {
    pub registry: RegistryHandle,
    /// Session multiplexer: fan-out, busy prompts, first-wins permissions.
    pub mux: Arc<crate::session_mux::SessionMux>,
    /// fs/terminal delegation to capable subscriber clients.
    pub delegator: Arc<crate::capabilities::Delegator>,
    /// Whether spawned agents may serve fs from their bundled MCP fallback
    /// (the buran-core config line) when no delegate exists.
    pub bundled_fs_fallback: bool,
    /// The connectome hub link (`_buran/hubLink` answer), set only when
    /// `--connectome` is on and the node started. `None` → the method
    /// errors honestly rather than inventing a link (the QR payload must
    /// be the published bytes, never a reconstruction).
    pub connectome_link: Option<ConnectomeLinkInfo>,
    /// The sessions-store root the hub scans for the catalog (ADR 0020).
    /// The SAME resolution the spawned children inherit: they call
    /// `Store::default_root()` (env-driven), so the hub must scan the
    /// very directory their transcripts land in.
    pub store_root: std::path::PathBuf,
    /// Single-entry cache over the disk scan (`catalog::CatalogCache`);
    /// the registry merge re-runs on every `hubListSessions` call.
    pub catalog_cache: std::sync::Arc<tokio::sync::Mutex<Option<crate::catalog::CatalogCacheData>>>,
}

/// The `_buran/hubLink` payload: the published link verbatim (bearer
/// secret included — the requester is a subscriber already inside the
/// trust boundary) and the link's display name.
#[derive(Debug, Clone)]
pub struct ConnectomeLinkInfo {
    pub link: String,
    pub name: String,
}

impl HubState {
    /// Subagents config as the attach route reads it (final-fix I2b):
    /// the SERVER-side config (hub v1 rule), loaded once per call — a
    /// broken config is an honest error, not a silent default. The
    /// three accessors keep the route free of inline config plumbing.
    fn subagents_config(&self) -> Result<buran_core::config::SubagentsConfig, String> {
        buran_core::config::Config::load(std::env::current_dir().ok().as_deref(), |var| {
            std::env::var(var).ok()
        })
        .map(|c| c.subagents)
        .map_err(|e| format!("config load failed: {e}"))
    }

    fn config_subagents_enabled(&self) -> Result<bool, String> {
        Ok(self.subagents_config()?.enabled)
    }

    fn subagents_max_children(&self) -> Result<usize, String> {
        Ok(self.subagents_config()?.max_children)
    }

    fn subagents_timeout_secs(&self) -> Result<u64, String> {
        Ok(self.subagents_config()?.timeout_secs)
    }

    pub fn new(registry: RegistryHandle) -> Self {
        Self::with_delegator(
            registry,
            Arc::new(crate::capabilities::Delegator::new()),
            true,
        )
    }

    /// Explicit constructor (tests inject a delegator; production wires
    /// the hub's shared one).
    pub fn with_delegator(
        registry: RegistryHandle,
        delegator: Arc<crate::capabilities::Delegator>,
        bundled_fs_fallback: bool,
    ) -> Self {
        let mut mux = crate::session_mux::SessionMux::unattached();
        // Resurrection seam (Task 9): the loader clones the state's spawn
        // knobs, reads the registry entry (cwd, agent_bin), spawns a fresh
        // agent, and attaches it — the mux's `agents` map gains the new
        // link, so the session's pump feeds the SAME subscribers.
        let registry_for_load = registry.clone();
        let delegator_for_load = Arc::clone(&delegator);
        let fallback_for_load = bundled_fs_fallback;
        let death_channel = mux.death_sender();
        // ONE store-root resolution for the whole state (ADR 0020): the
        // loader's ATIF-id fallback scans the same directory the struct
        // field exposes to the catalog and the children inherit.
        let store_root = buran_core::store::Store::default_root();
        let store_root_for_load = store_root.clone();
        // The loader closure is built BEFORE the mux is Arc'd (it belongs
        // to the mux itself), so the B1 inbound-request handlers get the
        // mux through this take-once slot, set right after `mux_arc`
        // exists below.
        mux.set_loader(Arc::new(move |session_id: String, mode: crate::session_mux::LoadMode| {
            let registry = registry_for_load.clone();
            let delegator = Arc::clone(&delegator_for_load);
            let death_channel = death_channel.clone();
            let store_root = store_root_for_load.clone();
            Box::pin(async move {
                // Fork: resolve the SOURCE (a hub id, or a bare transcript
                // id from the store) to a registry entry first — the entry
                // carries the source's cwd/agent_bin/store_id that the
                // fork child inherits. The fork gets the `session_id`
                // argument (the dispatcher-minted new hub id); the source
                // entry itself is never opened for writing.
                if let crate::session_mux::LoadMode::Fork { ref source } = mode {
                    let source_entry = resolve_fork_source(&registry, &store_root, source).await?;
                    let source_store_id = source_entry.store_id.clone().ok_or_else(|| {
                        format!("fork source '{source}' has no recorded transcript id")
                    })?;
                    let mut fork_entry = source_entry;
                    fork_entry.id = session_id.clone();
                    fork_entry.state = crate::registry::SessionState::Dead {
                        reason: "fork pending first spawn".to_string(),
                    };
                    // New child: `--fork <source store id>` mints a fresh
                    // transcript with lineage on its head. The hub stamps
                    // the child's `store_id` from the link below (the same
                    // match as the resume path), and the registry entry
                    // (`forked_from` rides the transcript head, the catalog
                    // reads it from there) is recorded only on success.
                    let spawned = crate::agent::spawn_process_fork(
                        &fork_entry,
                        Arc::clone(&delegator),
                        fallback_for_load,
                        None,
                        Some(&source_store_id),
                        take_mux_loader_slot(),
                        Some(death_channel.clone()),
                        None,
                    )
                    .await;
                    match spawned {
                        Ok(link) => {
                            let mut stamped = fork_entry;
                            stamped.store_id = Some(link.agent_session_id().to_string());
                            registry.upsert(stamped).await;
                            // Same PENDING_LINKS hand-off as the resume
                            // path: `SessionMux::load_with_mode` attaches
                            // after this closure returns.
                            PENDING_LINKS
                                .lock()
                                .expect("pending links lock")
                                .insert(session_id.clone(), link);
                            Ok(())
                        }
                        Err(error) => Err(error.to_string()),
                    }
                } else {
                // Any session on disk is loadable (ADR 0020): a transcript
                // id with no registry entry synthesizes one from the store
                // head and takes the normal resurrect path. Hub ids still
                // resolve through the registry — `registry.get` hits only
                // for them, everything else falls to the store. The entry
                // is Dead: the fresh `--resume` child (spawned below) takes
                // the transcript's write lock itself; the loader only reads
                // the head (lock-free).
                let entry = match registry.get(&session_id).await {
                    Some(entry) => entry,
                    None => {
                        // The id may be a LIVE hub child's transcript id
                        // (its registry entry is keyed by the hub id, not
                        // this id): a hit with a live link means the mux's
                        // own already-live gate never fired (it keys on the
                        // load argument). Mirror its error rather than
                        // double-spawning a second child on the transcript.
                        if registry
                            .list()
                            .await
                            .iter()
                            .any(|e| {
                                e.store_id.as_deref() == Some(session_id.as_str())
                                    && e.state == crate::registry::SessionState::Live
                            })
                        {
                            return Err(format!("session '{session_id}' is already live"));
                        }
                        let head = buran_core::store::Store::new(&store_root)
                            .head(&session_id)
                            .map_err(|_| {
                                format!("no registry entry or transcript for session '{session_id}'")
                            })?;
                        crate::registry::SessionEntry {
                            id: session_id.clone(),
                            store_id: Some(session_id.clone()),
                            subagent_of: None,
                            cwd: head.cwd.to_string_lossy().into_owned(),
                            agent_bin: crate::server::default_agent_bin(),
                            state: crate::registry::SessionState::Dead {
                                reason: "loaded from store".to_string(),
                            },
                        }
                    }
                };
                // Liveness authority is the mux's `agents` map (it holds
                // the live ACP connection; the registry entry is the
                // listing mirror). A load on a session with a live link
                // already failed in `SessionMux::load` before this loader
                // ran, so no Dead-only gate here — a registry entry stuck
                // at Live while the child died must still resurrect.
                // Resume the child by ITS transcript id, not the hub
                // id: `buran serve --resume` resolves against the
                // session store, which only ever saw the agent-minted
                // ATIF id (stamped into the entry at the first
                // spawn). A hub id here fails the store lookup and
                // the resurrect dies (found by e2e, Dec 2026).
                let resume = entry.store_id.clone().ok_or_else(|| {
                    format!(
                        "session '{session_id}' has no recorded transcript id; its agent died before answering session/new"
                    )
                })?;
                let mut entry_for_spawn = entry.clone();
                entry_for_spawn.id = resume;
                let spawned = crate::agent::spawn_process(
                    &entry_for_spawn,
                    Arc::clone(&delegator),
                    fallback_for_load,
                    // A clone of the SAME shared mux state (parked in the
                    // slot after `mux_arc`): the inbound-request handlers
                    // (B1) must broadcast to the same subscribers the
                    // live session uses.
                    take_mux_loader_slot(),
                    Some(death_channel.clone()),
                )
                .await;
                match spawned {
                    Ok(link) => {
                        // Record the synthesized entry ONLY on a successful
                        // spawn: the load dispatch (and the listing) reads
                        // the registry to mirror Dead → Live, and a failed
                        // resurrect must not leave a stale Dead row keyed by
                        // a transcript id no hub child owns. The ORIGINAL
                        // entry (hub id intact) is what gets stored — for
                        // registry-backed loads the entry is already there,
                        // and the dispatch's mirror upsert rewrites Live.
                        registry.upsert(entry).await;
                        // The spawner cannot reach the mux (it is inside
                        // the loader closure the mux owns); attachment
                        // happens in `SessionMux::load` after the loader
                        // returns. Hand the link back via the registry:
                        // a side channel would be a second owner for one
                        // link, so instead the loader stores it and
                        // `load` picks it up.
                        PENDING_LINKS
                            .lock()
                            .expect("pending links lock")
                            .insert(session_id.clone(), link);
                        Ok(())
                    }
                    Err(error) => Err(error.to_string()),
                }
                }
            })
        }));
        let mux_arc = Arc::new(mux);
        // Park the finished mux for the loader's spawn path (B1: the
        // inbound-request handlers need the same subscriber set).
        set_mux_loader_slot(Arc::clone(&mux_arc));
        // Liveness mirror (Task 13): the mux is the authority on agent
        // death (its spawn worker sees the turn fail); the registry entry
        // follows so `_buran/hubListSessions` reflects Dead without the
        // client having to trip over a failing prompt first. Dead flips
        // back to Live only via `session/load`.
        let dead_registry = registry.clone();
        let mux_for_watcher = Arc::clone(&mux_arc);
        tokio::spawn(async move {
            let mut dead = mux_for_watcher.dead_sessions();
            while let Ok(session_id) = dead.recv().await {
                // The link goes with the child: detach so `session/load`
                // sees a loadable (link-less) session, then mirror Dead
                // into the registry listing.
                mux_for_watcher.detach_agent(&session_id).await;
                dead_registry
                    .mark_dead(&session_id, "agent process exited".to_string())
                    .await;
            }
        });
        Self {
            registry,
            mux: mux_arc,
            delegator,
            bundled_fs_fallback,
            connectome_link: None,
            // Same env-driven resolution the children use: their
            // `Store::default_root()` respects XDG_STATE_HOME, so the
            // hub scans exactly where their transcripts land. Resolved
            // ONCE above and shared with the loader.
            store_root,
            catalog_cache: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
        }
    }
}

/// The `agent_bin` string for NEW hub-spawned sessions (ADR 0022 MEDIUM
/// fix): resolve the agent child at session-creation time instead of the
/// old hard-coded `"buran serve"` — thin-only installs (no legacy `buran`
/// anywhere) would break.
///
/// Resolution order: `buran-agent` on `PATH` (`serve --acp` — the
/// consolidated surface), then a legacy `buran` on `PATH`, then
/// `buran-agent` next to this executable, then the `"buran serve --acp"`
/// bare-name fallback string (PATH resolves it; the agent's own
/// deprecation hint covers the dialect flag on legacy builds). PATH
/// precedes next-to-exe because the tests stub the agent
/// through PATH while the real `buran-agent` sits in the shared cargo
/// target dir next to the hub under test — and in real deployments both
/// install locations put the binary on PATH.
///
/// NOTE: this order DIFFERS from the locator's `spawn_private_hub`
/// (`buran_hub_client::locator`), which is exe-dir-candidates-first.
/// Deliberate: the locator spawns a sibling binary from a known bundle
/// layout; the hub spawns an agent through a PATH-resolved command
/// string where PATH stubs (tests) and the user's installed agent must
/// win. Cross-referenced there; recorded in the ADR 0022 fix round.
pub fn default_agent_bin() -> String {
    fn which(name: &str) -> Option<std::path::PathBuf> {
        let path = std::env::var("PATH").ok()?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(exe_suffixed(name)))
            .find(|p| p.is_file())
    }
    if let Some(p) = which("buran-agent") {
        return format!("{} serve --acp", p.display());
    }
    if let Some(p) = which("buran") {
        return format!("{} serve --acp", p.display());
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(exe_suffixed("buran-agent"));
        if sibling.is_file() {
            return format!("{} serve --acp", sibling.display());
        }
    }
    "buran serve --acp".to_string()
}

/// Binary filename with the platform exe suffix (`buran` / `buran.exe`;
/// Windows executables are only findable with the suffix).
pub(crate) fn exe_suffixed(name: &str) -> String {
    let suffix = std::env::consts::EXE_SUFFIX;
    if suffix.is_empty() {
        name.to_string()
    } else {
        format!("{name}{suffix}")
    }
}

/// Run the hub on `socket` until SIGINT/SIGTERM. Writes the `hub.json`
/// state record at start, removes it on graceful shutdown.
pub async fn run(socket: &Path) -> anyhow::Result<()> {
    run_inner(
        socket,
        &state_file::record_path(),
        crate::registry::Registry::new().handle(),
        false,
    )
    .await
}

/// `run` plus the connectome accept path: announce, QR on stderr, inbound
/// sessions gated by `known_peers`. A connectome start failure leaves the
/// unix socket up and prints no QR (the feature is off, not fatal).
#[cfg(feature = "connectome")]
pub async fn run_connectome(socket: &Path) -> anyhow::Result<()> {
    run_inner(
        socket,
        &state_file::record_path(),
        crate::registry::Registry::new().handle(),
        true,
    )
    .await
}

/// `run` with an injected registry and record path (tests avoid touching
/// the real `~/.local/state`).
pub async fn run_with(
    socket: &Path,
    record: &Path,
    registry: RegistryHandle,
) -> anyhow::Result<()> {
    run_inner(socket, record, registry, false).await
}

async fn run_inner(
    socket: &Path,
    record: &Path,
    registry: RegistryHandle,
    connectome: bool,
) -> anyhow::Result<()> {
    if let Some(parent) = socket.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    // A stale socket file from a crashed previous hub would make bind fail,
    // but a LIVE hub must not be robbed of its socket: if the path still
    // answers the dialect handshake, refuse to start (SocketConnection
    // performs the full `b'J'` exchange, so a non-hub file fails it too).
    if buran_hub_client::transport::SocketConnection::connect_unix(socket)
        .await
        .is_ok()
    {
        anyhow::bail!("hub already listening at {}", socket.display());
    }
    let _ = tokio::fs::remove_file(socket).await;
    let listener = UnixListener::bind(socket)?;

    state_file::write(socket, Some(record))?;
    tracing::info!(socket = %socket.display(), "hub listening");

    let state = HubState::new(registry);
    // Moved into the accept task. Aborting that task on shutdown drops
    // the last `ConnectomeRuntime`, which closes the QUIC endpoint.
    // A start failure is the spec's degraded path: no QR, unix unaffected.
    // Without the `connectome` feature the flag degrades to a warning:
    // the binary still runs, it just cannot announce (ADR 0016).
    let connectome_task: Option<tokio::task::JoinHandle<()>> = if connectome {
        #[cfg(feature = "connectome")]
        {
            let mut state = state.clone();
            match crate::connectome_server::start_default().await {
                Ok(server) => {
                    server.print_qr();
                    // `_buran/hubLink` serves exactly the published bytes.
                    let link = server.link().encode();
                    state.connectome_link = Some(ConnectomeLinkInfo {
                        link,
                        name: "buran-hub".to_string(),
                    });
                    let state = state.clone();
                    Some(tokio::spawn(async move {
                        if let Err(e) = server.accept_loop(state).await {
                            tracing::warn!(error = %e, "connectome accept loop ended");
                        }
                    }))
                }
                Err(e) => {
                    tracing::warn!(error = %e, "connectome unavailable; serving the unix socket only");
                    None
                }
            }
        }
        #[cfg(not(feature = "connectome"))]
        {
            tracing::warn!("built without the connectome feature; --connectome is a no-op");
            None
        }
    } else {
        None
    };
    let mut shutdown = std::pin::pin!(shutdown_signal());

    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                let (stream, _addr) = match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        tracing::warn!(error = %e, "accept failed");
                        continue;
                    }
                };
                let state = state.clone();
                tokio::spawn(async move {
                    // Split here so `serve_connection` is generic over halves.
                    // The connectome accept path passes `accept_session`'s
                    // `(reader, writer)` to the same function — no second
                    // handshake, no second dispatch table.
                    let (reader, writer) = tokio::io::split(stream);
                    if let Err(e) = serve_connection(reader, writer, state).await {
                        tracing::warn!(error = %e, "connection ended with error");
                    }
                });
            }
        }
    }

    if let Some(task) = connectome_task {
        task.abort();
    }
    state_file::remove(Some(record))?;
    tracing::info!("hub shut down");
    Ok(())
}

/// SIGINT or SIGTERM, first one wins.
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

/// Global id source for hub→client JSON-RPC requests (fs/terminal
/// delegation). The id space is OFFSET from subscriber-initiated ids: a
/// subscriber's own request ids start at 1, so a method-less message with a
/// small id must NEVER be consulted against the delegation pending map
/// (before the offset, subscriber id 1 in flight collided with hub
/// delegation id 1 and the subscriber's response was swallowed by the
/// delegation waiter).
pub const HUB_RPC_ID_OFFSET: u64 = 1_000_000;

fn next_rpc_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(HUB_RPC_ID_OFFSET);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// One client connection: dialect handshake, then JSON-RPC dispatch loop.
///
/// Generic over already-split halves so the unix accept loop and the
/// connectome accept path share this function. `RawSocket::from_io` takes
/// the same `(reader, writer)` order, but wrapping and splitting again
/// would put a tokio mutex split on halves that are already independent
/// (`accept_session` / `tokio::io::split`). Callers pass the halves
/// straight in. `bridge_stream` wants `(writer, reader)` and is not used
/// here.
///
/// The same loop serves both directions: client→hub requests (dispatch
/// table) and hub→client requests (delegation responses), keyed by
/// `pending` correlation.
pub(crate) async fn serve_connection<R, W>(
    reader: R,
    writer: W,
    state: HubState,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_connection_preloaded(reader, writer, state, None).await
}

/// [`serve_connection`] plus one frame already read off the wire.
///
/// The connectome first-contact path reads the bootstrap `initialize`
/// before the dialect byte (an unknown peer is closed before that
/// handshake). Once the peer is admitted, this runs the same `b'J'`
/// exchange and the same dispatch loop; `preload` is that initialize,
/// answered before the next read. It is not a substitute for `b'J'`.
pub(crate) async fn serve_connection_preloaded<R, W>(
    mut reader: R,
    mut writer: W,
    state: HubState,
    mut preload: Option<Vec<u8>>,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    // OUTBOUND QUEUE — the single funnel to the socket, opened BEFORE
    // the dialect handshake so even the `b'J'` answer is written by the
    // writer task. Rationale: a connectome (QUIC) send stream observed
    // losing a write that followed the handshake write from a DIFFERENT
    // task (the transfer of the writer half across tasks dropped a
    // buffered byte on the wire — the first-contact test hung waiting
    // for the initialize reply the writer task reported as written).
    // One task owns the half from the first byte to the last, so there
    // is no cross-task transfer at all.
    let (to_client, mut outbound_rx) = tokio::sync::mpsc::channel::<ToClient>(256);

    // Dialect handshake, read side: the client sends `b'J'`; our answer
    // is queued below (the writer task starts immediately and drains
    // the queue — it is the only writer).
    let mut dialect = [0u8; 1];
    reader.read_exact(&mut dialect).await?;
    if dialect[0] != framing::DIALECT_BYTE {
        anyhow::bail!("unsupported hub dialect byte 0x{:02x}", dialect[0]);
    }
    to_client
        .send(ToClient::Raw {
            bytes: vec![framing::DIALECT_BYTE],
        })
        .await?;

    let per_conn = PerConnection {
        next_id: 0,
        client_label: format!("conn-{}", next_client_label()),
        sessions: std::collections::HashMap::new(),
    };
    let conn = Arc::new(Mutex::new(per_conn));
    let responder: crate::capabilities::Responder = make_responder(to_client.clone());

    // In-flight hub→client delegation requests, correlated by id.
    let pending: PendingMap = Arc::new(StdMutex::new(HashMap::new()));

    // Live session-update forwarder (Task 13): the connection's mux
    // label is registered SYNCHRONOUSLY here — before the dispatch can
    // run `session/new` / `session/prompt` / `session/load`, whose
    // subscribe calls look the label up (a spawn-task race here would
    // drop the very first session's subscription). This task drains the
    // mux sink and re-shapes mux envelopes (`session/update`,
    // `_buran/*`) into JSON-RPC notifications for the writer funnel.
    // When the connection tears down, the channel closes and it ends.
    let client_ref = {
        let label = conn.lock().await.client_label.clone();
        state.mux.register_client(&label).await
    };
    {
        let to_client = to_client.clone();
        let mut updates = match state.mux.subscribe_updates(&client_ref).await {
            Some(rx) => rx,
            // Unreachable for a just-registered client, but a silent
            // skip beats a panic in the connection setup path.
            None => return Ok(()),
        };
        tokio::spawn(async move {
            while let Some(update) = updates.recv().await {
                // Every mux envelope is NAMED (`{method, params}` —
                // final-fix M5/B1), so reshaping is just adding the
                // `jsonrpc` field; `acp_method` (redundant with `method`
                // here) is dropped. The untagged `MuxParams` serializes
                // to its inner value verbatim, so the wire shape is
                // unchanged.
                let envelope = serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": update.method,
                    "params": update.params,
                });
                let frame = match serde_json::to_vec(&envelope) {
                    Ok(f) => f,
                    Err(_) => break,
                };
                if to_client
                    .send(ToClient::Notification { frame })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    // MAIN loop — reader and writer in one task, multiplexed by select.
    // Dispatch runs DETACHED: a parked `session/prompt` (the whole
    // turn) must not stall this loop — reads, delegation fan-out and
    // notification forwarding continue while the reply travels back
    // through the queue below (the v1 loop ran dispatch inline and
    // froze the connection's entire update stream for the turn's
    // duration, so the end marker overtook the tail chunks). Keeping
    // the write half in THIS task also keeps every byte of the
    // connection in one task, matching the pre-refactor ownership the
    // connectome (QUIC) transport was exercised against.
    let mut writer_broken = false;
    loop {
        // Drain everything already queued before touching the socket:
        // the ordering contract is enqueue-order == wire-order.
        loop {
            match outbound_rx.try_recv() {
                Ok(item) => {
                    if !write_item(&mut writer, item, &pending).await {
                        writer_broken = true;
                        break;
                    }
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    writer_broken = true;
                    break;
                }
            }
        }
        if writer_broken {
            break;
        }

        // A connectome first-contact `initialize` was read before the
        // dialect byte: dispatch it once, then join the normal select.
        let incoming = if let Some(frame) = preload.take() {
            Some(frame)
        } else {
            tokio::select! {
            biased;
            queued = outbound_rx.recv() => {
                match queued {
                    Some(item) => {
                        if !write_item(&mut writer, item, &pending).await {
                            break;
                        }
                        continue;
                    }
                    // All senders gone: the dispatch tasks finished;
                    // keep reading the socket until it closes.
                    None => {
                        match framing::read_frame(&mut reader).await {
                            Ok(p) => Some(p),
                            Err(_) => break,
                        }
                    }
                }
            }
            frame = framing::read_frame(&mut reader) => match frame {
                Ok(p) => Some(p),
                Err(_) => break,
            },
            }
        };
        let payload = match incoming {
            Some(p) => p,
            None => break,
        };
        let message: serde_json::Value = match serde_json::from_slice(&payload) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "unparseable frame from subscriber");
                continue;
            }
        };

        // A response to a hub→client delegation request? Only ids in the
        // hub's OFFSET id space can be delegation correlations — a
        // subscriber response carrying its own small id (its own request
        // id space) must flow to the dispatch path untouched, never be
        // consumed by the pending map.
        if message.get("method").is_none() {
            if let Some(request_id) = message
                .get("id")
                .and_then(|i| i.as_u64())
                .filter(|id| *id >= HUB_RPC_ID_OFFSET)
            {
                let result = if let Some(err) = message.get("error") {
                    Err(err.to_string())
                } else {
                    Ok(message
                        .get("result")
                        .map(|r| r.to_string())
                        .unwrap_or_else(|| "null".to_string()))
                };
                if let Some(reply_tx) = take_pending(&pending, request_id) {
                    let _ = reply_tx.send(result);
                }
                continue;
            }
            // A response with no hub-range id: ignore (late reply after a
            // timeout already failed the attempt).
            continue;
        }

        let id = message
            .get("id")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let method = message
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .to_string();
        let params = message
            .get("params")
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        // Detached dispatch: the request is handled to completion in its
        // own task; the reply lands in the writer funnel when ready.
        // Ordering with streamed notifications holds because both funnel
        // through the same `to_client` queue (see the channel doc).
        let dispatch_state = state.clone();
        let dispatch_conn = Arc::clone(&conn);
        let dispatch_responder = Arc::clone(&responder);
        let dispatch_queue = to_client.clone();
        tokio::spawn(async move {
            let response = dispatch(
                &method,
                &params,
                &dispatch_state,
                &dispatch_conn,
                &dispatch_responder,
            )
            .await;
            let reply = match response {
                Ok(result) => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                }),
                Err(message) => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32000, "message": message},
                }),
            };
            match serde_json::to_vec(&reply) {
                Ok(frame) => {
                    let _ = dispatch_queue.send(ToClient::Reply { frame }).await;
                }
                Err(e) => tracing::error!(error = %e, "reply serialize failed"),
            }
        });
    }

    // Tear-down: detach the subscriber from delegation chains and the
    // mux (the writer funnel dies with this task; the forwarder task
    // ends when its sends start failing).
    let client_label = conn.lock().await.client_label.clone();
    state.delegator.client_gone(&client_label).await;
    state.mux.unregister_client(&client_label).await;
    Ok(())
}

/// Frame write plus flush. Quinn holds a bidirectional stream's bytes
/// until flush (or a watermark); without it the peer's `read_exact` of
/// the dialect answer never completes. A unix socket flush is a no-op
/// past the kernel buffer, so the existing socket tests are unchanged.
async fn write_framed<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> std::io::Result<()> {
    framing::write_frame(writer, payload).await?;
    writer.flush().await
}

/// Write one queued outbound item to the socket. `false` = the socket
/// is broken (write error or bounded-write timeout); the caller ends
/// the connection. Delegation REQUEST writes keep the bounded-write
/// rule (a stuck subscriber fails its own delegation attempt at
/// DELEGATION_TIMEOUT instead of stalling the loop forever).
async fn write_item<W: AsyncWrite + Unpin>(
    writer: &mut W,
    item: ToClient,
    pending: &PendingMap,
) -> bool {
    match item {
        ToClient::Notification { frame } => {
            let write = write_framed(writer, &frame);
            tokio::time::timeout(crate::capabilities::DELEGATION_TIMEOUT, write)
                .await
                .is_ok()
        }
        ToClient::Request { frame, reply_tx } => {
            let request_id = match extract_request_id(&frame) {
                Some(id) => id,
                None => {
                    // Malformed frame: fail this attempt honestly
                    // rather than correlating id 0.
                    let _ = reply_tx.send(Err("delegation frame failed to serialize".into()));
                    return true;
                }
            };
            if let Ok(mut p) = pending.lock() {
                p.insert(request_id, reply_tx);
            }
            let write = write_framed(writer, &frame);
            if tokio::time::timeout(crate::capabilities::DELEGATION_TIMEOUT, write)
                .await
                .is_err()
                && let Some(reply_tx) = take_pending(pending, request_id)
            {
                let _ = reply_tx.send(Err("write to subscriber timed out".into()));
            }
            true
        }
        ToClient::Reply { frame } => write_framed(writer, &frame).await.is_ok(),
        ToClient::Raw { bytes } => {
            use tokio::io::AsyncWriteExt;
            writer.write_all(&bytes).await.is_ok() && writer.flush().await.is_ok()
        }
    }
}

/// One queued hub→client item: a delegation request frame to write, with
/// the slot its correlated response must land in — a one-way
/// session-update notification (Task 13 live streaming) — or a reply to
/// one of the client's own requests (the detached dispatch's output).
enum ToClient {
    Request {
        frame: Vec<u8>,
        reply_tx: tokio::sync::oneshot::Sender<Result<String, String>>,
    },
    Notification {
        frame: Vec<u8>,
    },
    Reply {
        frame: Vec<u8>,
    },
    /// Raw bytes written verbatim (no length prefix) — the dialect
    /// handshake answer.
    Raw {
        bytes: Vec<u8>,
    },
}

/// Build the hub→client responder closure for one subscriber connection:
/// enqueue a delegation request frame plus its reply slot; the connection
/// loop writes the frame and correlates the response.
fn make_responder(
    to_client: tokio::sync::mpsc::Sender<ToClient>,
) -> crate::capabilities::Responder {
    Arc::new(move |method: &str, params: &serde_json::Value| {
        let to_client = to_client.clone();
        let method = method.to_string();
        let params = params.clone();
        Box::pin(async move {
            let request_id = next_rpc_id();
            let envelope = serde_json::json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "method": method,
                "params": params,
            });
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            to_client
                .send(ToClient::Request {
                    frame: serde_json::to_vec(&envelope)
                        .map_err(|e| format!("frame serialize failed: {e}"))?,
                    reply_tx,
                })
                .await
                .map_err(|_| "subscriber connection closed".to_string())?;
            // The delegator bounds each attempt with DELEGATION_TIMEOUT;
            // this await is covered by that.
            reply_rx
                .await
                .unwrap_or_else(|_| Err("subscriber connection dropped".to_string()))
        }) as Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
    })
}

/// Pull the numeric id out of an already-serialized request envelope.
/// `None` for malformed frames — never correlate id 0 (a malformed frame
/// must fail its own delegation attempt, not hijack a hypothetical slot).
fn extract_request_id(frame: &[u8]) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(frame)
        .ok()?
        .get("id")?
        .as_u64()
}

/// The `session/prompt` result: the turn's real stop reason, in the
/// snake_case wire shape clients (`StopReason::from_wire` on the TUI
/// side) already parse.
fn stop_reason_json(response: &PromptResponse) -> serde_json::Value {
    serde_json::json!({ "stopReason": serde_json::to_value(response.stop_reason).unwrap_or_else(|_| "end_turn".into()) })
}

/// Remove and return one pending reply slot.
fn take_pending(
    pending: &PendingMap,
    request_id: u64,
) -> Option<tokio::sync::oneshot::Sender<Result<String, String>>> {
    pending.lock().ok()?.remove(&request_id)
}

/// Successful dispatch result (already JSON-shaped).
type DispatchResult = Result<serde_json::Value, String>;

/// In-flight hub→client delegation requests, correlated by id.
type PendingMap = Arc<StdMutex<HashMap<u64, tokio::sync::oneshot::Sender<Result<String, String>>>>>;

/// Monotonic per-connection label source (delegator key).
fn next_client_label() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Session bookkeeping local to one client connection: maps the
/// connection's session ids to their registry entries' agent children
/// (agent attachment per session is a Task 7+ item; registry wiring is
/// live now).
struct PerConnection {
    next_id: u64,
    /// This connection's label in the delegator (set at initialize; the
    /// registry's owner tracking decides `is_owner`, not the label).
    client_label: String,
    #[allow(dead_code)] // consumed when per-session agents attach.
    sessions: std::collections::HashMap<String, SessionEntry>,
}

/// The dispatch table over the FIXED method list. `session/prompt` and
/// `session/cancel` forward through the mux; the remaining `session/*`
/// stubs are filled by later tasks.
async fn dispatch(
    method: &str,
    params: &serde_json::Value,
    state: &HubState,
    conn: &Arc<Mutex<PerConnection>>,
    responder: &crate::capabilities::Responder,
) -> DispatchResult {
    match method {
        // ACP initialize: negotiate protocol version AND register the
        // subscriber's client capabilities with the delegator, binding the
        // real hub→client responder (the fs/* request closure over this
        // connection). is_owner=false here: ownership is a session-level
        // fact (the session creator), set on `session/new`.
        "initialize" => {
            let caps = params
                .get("clientCapabilities")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let fs = caps.get("fs");
            let client_caps = crate::capabilities::ClientCaps {
                fs: fs
                    .and_then(|f| f.get("readTextFile").or_else(|| f.get("writeTextFile")))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                terminal: caps
                    .get("terminal")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            };
            let client = conn.lock().await.client_label.clone();
            state
                .delegator
                .register_with_responder(&client, client_caps, false, Arc::clone(responder))
                .await;
            // Register the connection with the mux too (Task 13): every
            // live subscriber gets a stable ClientRef so `session/prompt`
            // auto-subscribes and permission broadcasts address it.
            state.mux.register_client(&client).await;
            Ok(serde_json::json!({
                "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(serde_json::json!(1)),
                "agentCapabilities": {},
                "authMethods": [],
            }))
        }
        "session/new" => {
            // I3 ruling (final fix): the hub v1 dialect PARSES
            // `mcp_servers` (protocol.rs SessionNewParams) but the hub
            // uses SERVER-SIDE config only — a client-supplied MCP list
            // is rejected with a clear error rather than silently
            // dropped. (Wire-compat note: `buran-tui`/`buran-webui` send
            // an empty list and are unaffected.)
            if params
                .get("mcp_servers")
                .and_then(|m| m.as_array())
                .is_some_and(|list| !list.is_empty())
            {
                return Err(
                    "the hub ignores client-supplied mcp_servers (v1 uses server-side config only); \
                     configure MCP servers in the hub's config/.mcp.json instead"
                        .to_string(),
                );
            }
            let session_id = mint_session_id(conn).await;
            let cwd = params
                .get("cwd")
                .and_then(|c| c.as_str())
                .unwrap_or_default()
                .to_string();
            let entry = SessionEntry {
                id: session_id.clone(),
                store_id: None,
                subagent_of: None,
                cwd,
                agent_bin: default_agent_bin(),
                state: SessionState::Live,
            };
            state.registry.upsert(entry.clone()).await;
            conn.lock().await.sessions.insert(session_id.clone(), entry);
            // The connection that creates a session is its owner: it heads
            // every delegation chain for that session (session-level fact,
            // set once per connection here).
            let client = conn.lock().await.client_label.clone();
            state.delegator.set_owner(&client).await;
            // The creator is auto-subscribed (Task 13): the first
            // permission question and every live turn update must reach
            // the connection that minted the session even if it never
            // prompts (the webui dashboard case).
            if let Some(client_ref) = state.mux.client(&client).await {
                state.mux.subscribe(&session_id, client_ref).await;
            }
            // Spawn the agent child NOW (Task 13 — the spec's flow:
            // `session/new` is what starts the agent; `session/load`
            // resurrects). Without a live link the session registers
            // but every prompt fails "no agent attached", which is what
            // the pre-Task-13 stub behavior did. A spawn failure is
            // returned honestly to the session creator (the registry
            // entry stays, Dead, so `session/load` can retry).
            let entry = state
                .registry
                .get(&session_id)
                .await
                .expect("entry just upserted");
            // Unlike the load path (whose loader parks the link in
            // PENDING_LINKS because it runs inside the mux's closure),
            // this spawn returns the link directly.
            match crate::agent::spawn_process_with(
                &entry,
                Arc::clone(&state.delegator),
                state.bundled_fs_fallback,
                None,
                // The inbound-request handlers (B1) broadcast through the
                // same mux the session subscribes under.
                (*state.mux).clone(),
                Some(state.mux.death_sender()),
                None,
            )
            .await
            {
                Ok(link) => {
                    // Remember the child's transcript id: the resume
                    // anchor for a resurrect after this child dies
                    // (the hub id is meaningless to a fresh `buran
                    // serve --resume`).
                    let mut stamped = entry.clone();
                    stamped.store_id = Some(link.agent_session_id().to_string());
                    state.registry.upsert(stamped).await;
                    state.mux.attach(&session_id, link).await;
                    state.mux.ensure_session_pump(&session_id).await;
                    Ok(serde_json::json!({ "sessionId": session_id }))
                }
                Err(error) => {
                    let mut dead_entry = entry;
                    dead_entry.state = SessionState::Dead {
                        reason: error.to_string(),
                    };
                    state.registry.upsert(dead_entry).await;
                    Err(error.to_string())
                }
            }
        }
        "session/load" => {
            let session_id = params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string();
            let fork = params
                .get("fork")
                .and_then(|f| f.as_bool())
                .unwrap_or(false);
            let client_label = conn.lock().await.client_label.clone();
            // Fork: the load targets a NEW hub session id (the child
            // mints a fresh transcript via `--fork`); the client-sent id
            // is only the fork SOURCE. The mux keys the live link under
            // the new id, and that id is what the response returns —
            // subsequent prompts/cancels must address the fork, not the
            // source (which stays untouched, resumable as before).
            let (load_id, mode) = if fork {
                (
                    mint_session_id(&conn).await,
                    crate::session_mux::LoadMode::Fork {
                        source: session_id.clone(),
                    },
                )
            } else {
                (session_id.clone(), crate::session_mux::LoadMode::Resume)
            };
            // The mux answers; the hub's own registry copy mirrors the
            // outcome (Dead → Live) for `_buran/hubListSessions`.
            match state.mux.load_with_mode(&load_id, mode).await {
                Ok(()) => {
                    // The loader's connection owns the load response and
                    // must receive the agent's replayed `session/update`
                    // notifications (Task 13): the replay fan-out rides
                    // the same subscription every live turn uses.
                    if let Some(client) = state.mux.client(&client_label).await {
                        state.mux.subscribe(&load_id, client).await;
                    }
                    if let Some(entry) = state.registry.get(&load_id).await {
                        let mut entry = entry;
                        entry.state = SessionState::Live;
                        state.registry.upsert(entry).await;
                    }
                    Ok(serde_json::json!({ "sessionId": load_id, "restored": true }))
                }
                Err(crate::session_mux::MuxError::Busy) => {
                    Err("session is busy with another turn".to_string())
                }
                Err(error) => Err(error.to_string()),
            }
        }
        "session/prompt" => {
            let session_id = params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string();
            // Blocks arrive as loose JSON; ACP prompts are typed
            // content blocks, so parse here (one honest error at the
            // boundary) instead of shipping Values through the mux.
            let blocks: Vec<ContentBlock> = params
                .get("blocks")
                .and_then(|b| b.as_array())
                .map(|list| {
                    list.iter()
                        .map(|b| serde_json::from_value::<ContentBlock>(b.clone()))
                        .collect::<Result<Vec<_>, _>>()
                })
                .unwrap_or_else(|| Ok(Vec::new()))
                .map_err(|e| format!("malformed prompt block: {e}"))?;
            let client_label = conn.lock().await.client_label.clone();
            // Live streaming (Task 13): the connection that prompts a
            // session is auto-subscribed BEFORE the turn spawns — the
            // TUI's natural flow (initialize → session/new → prompt →
            // next_event loop) must not depend on the client knowing to
            // call an explicit subscribe. Already-subscribed refs
            // overwrite harmlessly (same key, fresh channel — but the
            // same client cannot prompt twice concurrently anyway, the
            // second gets Busy first).
            if let Some(client) = state.mux.client(&client_label).await {
                state.mux.subscribe(&session_id, client).await;
            }
            // Streaming dialect ruling (final): one truth per turn — the
            // `session/prompt` response IS the turn end (the ACP
            // contract). Parking it here is safe: this dispatch task is
            // DETACHED from the connection loop (see serve_connection's
            // reader loop), so the turn's duration blocks nothing, and
            // the reply re-enters the same writer funnel as the streamed
            // chunks — ordering (chunks before the end marker) holds by
            // construction. An earlier revision resolved instantly with
            // a fabricated `end_turn`; clients keyed their streaming
            // lifecycle on it and painted the end marker before any
            // text arrived.
            match state.mux.prompt_turn(&session_id, blocks).await {
                Ok(outcome_rx) => {
                    tracing::debug!(%session_id, "prompt turn spawned; response parked on its outcome");
                    match outcome_rx.await {
                        Ok(Ok(response)) => Ok(stop_reason_json(&response)),
                        Ok(Err(error)) => Err(error),
                        // The completion task died without reporting
                        // (hub shutting down): report honestly rather
                        // than hang the client.
                        Err(_) => Err("turn outcome lost: hub is shutting down".to_string()),
                    }
                }
                Err(crate::session_mux::MuxError::Busy) => {
                    tracing::debug!(%session_id, "prompt turn busy");
                    Err("session is busy with another turn".to_string())
                }
                Err(error) => {
                    tracing::debug!(%session_id, %error, "prompt turn rejected");
                    Err(error.to_string())
                }
            }
        }
        "session/cancel" => {
            let session_id = params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string();
            state
                .mux
                .cancel(&session_id)
                .await
                .map(|()| serde_json::Value::Null)
                .map_err(|error| error.to_string())
        }
        // Typed protocol methods (the mux-level mock in session_mux.rs
        // tests covers the notification contract): v1 forwards the raw
        // params verbatim to the session's agent connection, the way the
        // bridge forwards everything else. A session with no agent is an
        // honest error.
        "session/set_mode" | "session/set_model" => {
            let session_id = params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string();
            match state.mux.agent_for(&session_id).await {
                Some(agent) => agent
                    .forward_method(method, params)
                    .await
                    .map(|()| serde_json::Value::Null)
                    .map_err(crate::session_mux::MuxError::Agent)
                    .map_err(|error| error.to_string()),
                None => Err(format!("no agent attached for session '{session_id}'")),
            }
        }
        "_buran/permissionReply" => {
            let request_id = params
                .get("request_id")
                .and_then(|r| r.as_i64())
                .unwrap_or_default();
            let outcome = params
                .get("outcome")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            match state.mux.permission_reply(request_id, outcome).await {
                Ok(()) => Ok(serde_json::Value::Null),
                Err(crate::session_mux::MuxError::AlreadyResolved) => {
                    Err("permission request already resolved".to_string())
                }
                Err(error) => Err(error.to_string()),
            }
        }
        // The catalog: disk store scan (mtime-cached) merged with the
        // registry (ADR 0020) — the store is the record, the registry
        // only mirrors hub-managed children.
        "_buran/hubListSessions" => {
            let rows =
                crate::catalog::list(&state.store_root, &state.registry, &state.catalog_cache)
                    .await;
            // The wire shape keeps the registry-era envelope: existing
            // clients (restore path, tests) read `result.sessions`.
            Ok(serde_json::json!({ "sessions": rows }))
        }
        // The hub's own connectome link, for clients that render a QR for
        // OTHER devices (the requester reached this hub some other way).
        // Off or failed start = a clear error, never a reconstructed link:
        // the bearer secret lives only in the published bytes.
        "_buran/hubLink" => match &state.connectome_link {
            Some(info) => Ok(serde_json::json!({
                "link": info.link,
                "name": info.name,
            })),
            None => {
                Err("connectome is not enabled on this hub (start with --connectome)".to_string())
            }
        },
        // Subagents facade attach (ADR 0019, Task 5): a spawned agent
        // child authenticates by claiming its hub session id over this
        // dialect route; the hub validates the claim against the registry
        // (the claim is NOT the authority) and answers the attach
        // descriptor: the tool names (with `spawn` withheld for a child
        // — the honest-tool-list rule) and the subagents config. The
        // facade's tools are served over the child's own stdio MCP
        // process (`buran subagents --serve`), which performs this
        // round-trip before serving rmcp.
        "_buran/subagentsAttach" => {
            // Final-fix I2b: this route VALIDATES the claim and answers
            // the descriptor — it does NOT serve the facade. The facade's
            // tools run in the caller's own stdio MCP process
            // (`buran subagents --serve`); serving an rmcp handler over
            // this framed socket dialect is not a thing the v1 protocol
            // speaks, so the earlier code that built a full facade here
            // (and answered the descriptor from it) pretended to a
            // serving this route never does. Validation is the real
            // work: unknown/not-live caller → honest error; depth → the
            // tool list the caller's facade must advertise.
            let claimed_session = params
                .get("sessionId")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string();
            if !state.config_subagents_enabled()? {
                return Err("subagents are disabled in the hub config".to_string());
            }
            let entry = state
                .registry
                .get(&claimed_session)
                .await
                .ok_or_else(|| format!("unknown session: {claimed_session}"))?;
            if entry.state != SessionState::Live {
                return Err(format!("session {claimed_session} is not live"));
            }
            let depth2 = entry.subagent_of.is_some();
            let tools: Vec<String> = if depth2 {
                vec!["list".into(), "send".into(), "wait".into()]
            } else {
                vec!["spawn".into(), "list".into(), "send".into(), "wait".into()]
            };
            Ok(serde_json::json!({
                "server": "buran-subagents",
                "sessionId": claimed_session,
                "tools": tools,
                "maxChildren": state.subagents_max_children()?,
                "timeoutSecs": state.subagents_timeout_secs()?,
            }))
        }
        other => Err(format!("method not found: {other}")),
    }
}

async fn mint_session_id(conn: &Arc<Mutex<PerConnection>>) -> String {
    let mut conn = conn.lock().await;
    conn.next_id += 1;
    format!("hub-{}-{}", now_millis(), conn.next_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    use buran_hub_client::framing;
    use buran_hub_client::transport::SocketConnection;

    /// Serializes the tests that repoint `XDG_STATE_HOME` (Edition 2024
    /// makes env mutation unsafe precisely because of these races).
    static ENV_LOCK: StdMutex<()> = StdMutex::new(());

    /// A subscriber half speaking hub framing over an in-process socket
    /// pair (no tempdir, no real accept loop).
    struct TestSubscriber {
        stream: tokio::net::UnixStream,
    }

    impl TestSubscriber {
        async fn write_frame(&mut self, payload: &[u8]) {
            framing::write_frame(&mut self.stream, payload)
                .await
                .unwrap();
        }

        async fn read_frame(&mut self) -> serde_json::Value {
            let frame = framing::read_frame(&mut self.stream).await.unwrap();
            serde_json::from_slice(&frame).unwrap()
        }

        /// Perform the `b'J'` dialect handshake as the client side.
        async fn handshake(&mut self) {
            use tokio::io::AsyncWriteExt;
            self.stream
                .write_all(&[framing::DIALECT_BYTE])
                .await
                .unwrap();
            let mut answer = [0u8; 1];
            tokio::io::AsyncReadExt::read_exact(&mut self.stream, &mut answer)
                .await
                .unwrap();
            assert_eq!(answer[0], framing::DIALECT_BYTE);
        }
    }

    /// Preload dispatch path over an in-process duplex pair: a frame
    /// preloaded before the handshake (the connectome first-contact
    /// proof) must be dispatched and its reply delivered. Regression
    /// guard for the writer-funnel refactor.
    #[tokio::test]
    async fn preloaded_initialize_reply_is_delivered() {
        use tokio::io::AsyncWriteExt;
        let (hub_end, sub_end) = tokio::net::UnixStream::pair().unwrap();
        let state = HubState::new(crate::registry::Registry::new().handle());
        let (reader, writer) = tokio::io::split(hub_end);
        let preload = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 1}
        })
        .to_string()
        .into_bytes();
        tokio::spawn(serve_connection_preloaded(
            reader,
            writer,
            state,
            Some(preload),
        ));
        let mut sub = sub_end;
        sub.write_all(&[framing::DIALECT_BYTE]).await.unwrap();
        let mut answer = [0u8; 1];
        tokio::io::AsyncReadExt::read_exact(&mut sub, &mut answer)
            .await
            .unwrap();
        assert_eq!(answer[0], framing::DIALECT_BYTE);
        let frame = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            framing::read_frame(&mut sub),
        )
        .await
        .expect("initialize reply timed out")
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(v["id"], 1);
    }

    /// Spawn `serve_connection` over a socket pair with a fresh HubState;
    /// returns (state, subscriber end). `serve_connection` performs the
    /// handshake on its end.
    async fn paired_subscriber() -> (HubState, TestSubscriber) {
        let (hub_end, sub_end) = tokio::net::UnixStream::pair().unwrap();
        // Hermetic store: `session/new` here spawns a REAL `buran serve`
        // child (whatever `buran` sits on PATH), whose transcript would
        // land in the developer's default store and leak into other
        // tests' catalog scans. Point XDG_STATE_HOME at a tempdir — both
        // the state snapshot (resolved at construction) and the child
        // inherit it. The ENV_LOCK serializes env mutation (Edition 2024
        // unsafe-env precedent in registry.rs tests).
        let store_dir = tempfile::tempdir().unwrap();
        // Hermetic PATH too: `default_agent_bin` resolves `buran-agent`/
        // `buran` from PATH, and a dev machine may carry a STALE installed
        // buran (pre-`--acp`) that the spawn then fails against. A stub
        // `buran` answering the canned ACP handshake keeps the fixture
        // agent-agnostic — same shape as the attach/e2e tests' stubs.
        let stub_dir = store_dir.path().join("stub-bin");
        std::fs::create_dir_all(&stub_dir).unwrap();
        let stub = stub_dir.join("buran");
        std::fs::write(
            &stub,
            r#"#!/bin/bash
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":"\([^"]*\)".*/\1/')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"sessionId":"fake-agent-session"}}\n' "$id"
      ;;
  esac
done
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old_path = std::env::var("PATH").unwrap_or_default();
        let state = {
            let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            unsafe {
                std::env::set_var("XDG_STATE_HOME", store_dir.path().join("state"));
                std::env::set_var("PATH", format!("{}:{old_path}", stub_dir.display()));
            }
            HubState::new(crate::registry::Registry::new().handle())
            // Guard dropped here — clippy forbids holding a std guard
            // across await; the state snapshot above is what matters.
        };
        // The stub must outlive the fixture: the session/new spawn happens
        // LATER in the test, and default_agent_bin re-stats the stub from
        // PATH. Forgetting the tempdir leaks it for the process lifetime
        // (test processes are one-shot; the state snapshot already pinned
        // XDG_STATE_HOME the same way).
        std::mem::forget(store_dir);
        let (reader, writer) = tokio::io::split(hub_end);
        tokio::spawn(serve_connection(reader, writer, state.clone()));
        let mut sub = TestSubscriber { stream: sub_end };
        sub.handshake().await;
        (state, sub)
    }

    /// Register the subscriber as the sole fs delegate, the way a real
    /// `initialize` does (bound responder reachable through the delegator).
    async fn initialize_fs_subscriber(sub: &mut TestSubscriber) {
        sub.write_frame(
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": 1,
                    "clientCapabilities": {"fs": {"readTextFile": true}}}
            })
            .to_string()
            .as_bytes(),
        )
        .await;
        let reply = sub.read_frame().await;
        assert_eq!(reply["id"], 1);
    }

    /// Idle subscriber: the hub-initiated delegation request must be
    /// written to the socket PROMPTLY (far inside DELEGATION_TIMEOUT)
    /// even though the subscriber sends nothing after `initialize`.
    /// Regression: the loop parked in `read_frame` and only drained the
    /// delegation queue when the subscriber happened to send, stalling
    /// healthy idle subscribers to timeout.
    #[tokio::test]
    async fn idle_subscriber_receives_delegation_promptly() {
        let (state, mut sub) = paired_subscriber().await;
        initialize_fs_subscriber(&mut sub).await;

        // Fire the delegation concurrently; it will time out (the
        // subscriber never answers), which is the slow part we must NOT
        // gate the request write behind.
        let delegating = {
            let state = state.clone();
            tokio::spawn(async move {
                state
                    .delegator
                    .fs_read("s1", "/tmp/a.txt")
                    .await
                    .unwrap_err()
            })
        };
        let request =
            tokio::time::timeout(std::time::Duration::from_millis(1500), sub.read_frame())
                .await
                .expect("delegation request never reached the idle subscriber");
        assert_eq!(request["method"], "fs/read_text_file");
        assert!(
            request["id"].as_u64().unwrap() >= HUB_RPC_ID_OFFSET,
            "hub-initiated ids live in the offset id space"
        );
        delegating.abort();
    }

    /// Concurrent collision: the subscriber's OWN request id 1 is in
    /// flight while a hub delegation (offset id 1_000_001) fires; the
    /// subscriber's response must be routed to its dispatch reply, NOT
    /// consumed by the delegation waiter (and vice versa).
    #[tokio::test]
    async fn subscriber_and_hub_ids_do_not_collide() {
        let (state, mut sub) = paired_subscriber().await;
        initialize_fs_subscriber(&mut sub).await;

        // Subscriber fires its own request id 1 — one that the hub
        // dispatch handles slowly? All dispatch arms are fast; use
        // `session/prompt` on an unknown session... also fast. Instead:
        // the collision scenario is about RESPONSE ROUTING, so we can
        // interleave: subscriber sends its id-1 request, then the hub
        // fires a delegation; the subscriber then answers the DELEGATION
        // and receives the reply for its own id 1.
        sub.write_frame(
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1,
                "method": "session/new", "params": {"cwd": "/tmp"}
            })
            .to_string()
            .as_bytes(),
        )
        .await;
        // Hub-side delegation while the subscriber's id-1 request is
        // being processed (its response not yet written).
        let delegating = {
            let state = state.clone();
            tokio::spawn(async move {
                // Answer the delegation request when it arrives, with the
                // HUB id, and observe the resolved contents.
                state.delegator.fs_read("s1", "/tmp/b.txt").await
            })
        };

        // First frame back is EITHER the session/new reply or the
        // delegation request — both must arrive; the delegation answer we
        // send must carry the HUB id (offset space) so routing is exact.
        let mut got_session_reply = false;
        let mut got_delegation = false;
        for _ in 0..2 {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(3), sub.read_frame())
                .await
                .expect("frames stalled");
            if frame.get("method").is_some() {
                let id = frame["id"].as_u64().expect("delegation id");
                assert!(id >= HUB_RPC_ID_OFFSET, "delegation id in hub space");
                got_delegation = true;
                // Answer it; the result flows to the delegator waiter.
                sub.write_frame(
                    serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": "delegated-contents"
                    })
                    .to_string()
                    .as_bytes(),
                )
                .await;
            } else if frame["id"] == 1 && frame.get("method").is_none() {
                // The subscriber's own reply. Before the offset fix, this
                // could be swallowed by the delegation pending map if the
                // hub had fired delegation id 1.
                assert!(
                    frame.get("result").is_some(),
                    "subscriber's own id-1 reply must not be an error: {frame}"
                );
                got_session_reply = true;
            }
        }
        assert!(got_session_reply, "subscriber's own reply arrived");
        assert!(got_delegation, "hub delegation request arrived");
        let contents = tokio::time::timeout(std::time::Duration::from_secs(3), delegating)
            .await
            .expect("delegation never resolved")
            .unwrap()
            .expect("delegation answered");
        assert_eq!(contents, "\"delegated-contents\"");
    }

    /// A subscriber's `initialize` with fs client capabilities registers
    /// it with the delegator: `has_fs_delegate()` flips, and the
    /// advertisement would then declare fs to spawned agents.
    #[tokio::test]
    async fn initialize_registers_subscriber_fs_capabilities() {
        let state = HubState::new(crate::registry::Registry::new().handle());
        assert!(!state.delegator.has_fs_delegate());

        let conn = Arc::new(Mutex::new(PerConnection {
            next_id: 0,
            client_label: next_client_label().to_string(),
            sessions: std::collections::HashMap::new(),
        }));
        let params = serde_json::json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": { "readTextFile": true, "writeTextFile": true },
            },
        });
        let responder: crate::capabilities::Responder = Arc::new(|_m, _p| {
            Box::pin(async { Err("test responder".to_string()) })
                as Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
        });
        let result = dispatch("initialize", &params, &state, &conn, &responder)
            .await
            .expect("initialize succeeds");
        assert_eq!(result["protocolVersion"], 1);

        assert!(
            state.delegator.has_fs_delegate(),
            "initialize with fs caps must register the subscriber"
        );
        assert!(!state.delegator.has_terminal_delegate());

        // And the advertisement is now honest about it.
        let advertised = crate::capabilities::advertise(&state.delegator);
        assert!(advertised.fs.read_text_file);
    }

    /// `initialize` without capabilities registers a capability-less
    /// subscriber — it must NOT flip the delegator.
    #[tokio::test]
    async fn initialize_without_capabilities_registers_nothing() {
        let state = HubState::new(crate::registry::Registry::new().handle());
        let conn = Arc::new(Mutex::new(PerConnection {
            next_id: 0,
            client_label: next_client_label().to_string(),
            sessions: std::collections::HashMap::new(),
        }));
        let responder: crate::capabilities::Responder = Arc::new(|_m, _p| {
            Box::pin(async { Err("test responder".to_string()) })
                as Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
        });
        dispatch(
            "initialize",
            &serde_json::json!({ "protocolVersion": 1 }),
            &state,
            &conn,
            &responder,
        )
        .await
        .unwrap();
        assert!(!state.delegator.has_fs_delegate());
    }

    /// `_buran/hubLink` answers the published bytes verbatim when the
    /// connectome node is up, and errors honestly (never a reconstructed
    /// link) when it is off.
    #[tokio::test]
    async fn hub_link_answers_published_bytes_or_errors() {
        let state = HubState::new(crate::registry::Registry::new().handle());
        let conn = Arc::new(Mutex::new(PerConnection {
            next_id: 0,
            client_label: next_client_label().to_string(),
            sessions: std::collections::HashMap::new(),
        }));
        let responder: crate::capabilities::Responder = Arc::new(|_m, _p| {
            Box::pin(async { Err("test responder".to_string()) })
                as Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
        });

        // Off: clear error, no link-shaped payload.
        let err = dispatch(
            "_buran/hubLink",
            &serde_json::json!({}),
            &state,
            &conn,
            &responder,
        )
        .await
        .unwrap_err();
        assert!(err.contains("connectome"), "{err}");

        // On: link echoes verbatim, name carried.
        let mut state = state;
        state.connectome_link = Some(ConnectomeLinkInfo {
            link: "buran://hub?i=ab&v=1&k=deadbeef".into(),
            name: "buran-hub".into(),
        });
        let result = dispatch(
            "_buran/hubLink",
            &serde_json::json!({}),
            &state,
            &conn,
            &responder,
        )
        .await
        .unwrap();
        assert_eq!(result["link"], "buran://hub?i=ab&v=1&k=deadbeef");
        assert_eq!(result["name"], "buran-hub");
    }

    #[tokio::test]
    async fn reject_second_hub_on_live_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("hub.sock");
        let record = dir.path().join("hub.json");
        // Hermetic catalog: the hub resolves its store root from
        // XDG_STATE_HOME; point it at the tempdir so the empty-store
        // assertions below cannot see the developer's real sessions.
        // SAFETY: test binary; the guard serializes env mutation across
        // the tests that read it (see ENV_LOCK below), and is dropped
        // before the next await (clippy forbids holding it across).
        let first_registry = {
            let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            unsafe {
                std::env::set_var("XDG_STATE_HOME", dir.path().join("state"));
            }
            crate::registry::Registry::new().handle()
        };
        let record_clone = record.clone();
        let first = tokio::spawn({
            let socket = socket.clone();
            async move { run_with(&socket, &record_clone, first_registry).await }
        });
        let mut conn = None;
        for _ in 0..50 {
            if let Ok(c) = SocketConnection::connect_unix(&socket).await {
                conn = Some(c);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let _conn = conn.expect("first hub did not accept connections");

        // A second hub on the same path must refuse to start...
        let second = run_with(
            &socket,
            &dir.path().join("other.json"),
            RegistryHandle::default(),
        )
        .await;
        let error = second.unwrap_err();
        assert!(error.to_string().contains("already listening"), "{error}");

        // ...and the first hub must still answer (its socket was not stolen).
        let mut conn = SocketConnection::connect_unix(&socket)
            .await
            .expect("first hub unreachable after takeover attempt");
        let result = conn
            .send(buran_hub_client::protocol::HubRequest::ListSessions)
            .await
            .unwrap();
        // Catalog rows (ADR 0020): an empty REGISTRY still lists store
        // rows — what must be empty is the hub-managed subset.
        assert!(
            result["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["hub_id"].is_null()),
            "empty registry must list no hub-managed rows: {result}"
        );

        first.abort();
    }

    /// End-to-end through a real bound socket path: handshake, dispatch,
    /// registry visible. Uses the client `SocketConnection` exactly like
    /// production.
    #[tokio::test]
    async fn serves_list_sessions_over_socket() {
        let dir = tempfile::tempdir().unwrap();
        // Hermetic catalog (see reject_second_hub_on_live_socket): the
        // guard serializes env mutation against the sibling test and is
        // dropped before the next await.
        let registry = {
            let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            unsafe {
                std::env::set_var("XDG_STATE_HOME", dir.path().join("state"));
            }
            crate::registry::Registry::new().handle()
        };
        let socket = dir.path().join("hub.sock");
        let record = dir.path().join("hub.json");
        let registry_for_assert = registry.clone();
        let record_clone = record.clone();
        let task = tokio::spawn({
            let socket = socket.clone();
            async move { run_with(&socket, &record_clone, registry).await }
        });

        // Poll for readiness: bind happens before the state file write.
        let mut conn = None;
        for _ in 0..50 {
            if let Ok(c) = SocketConnection::connect_unix(&socket).await {
                conn = Some(c);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let mut conn = conn.expect("hub did not accept connections");

        // Empty registry: no hub-managed rows (store rows may still be
        // listed — the disk store is the record, ADR 0020).
        let result = conn
            .send(buran_hub_client::protocol::HubRequest::ListSessions)
            .await
            .unwrap();
        assert!(
            result["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["hub_id"].is_null()),
            "empty registry must list no hub-managed rows: {result}"
        );

        // A live registry entry appears in the listing.
        registry_for_assert
            .upsert(crate::registry::SessionEntry {
                id: "s1".into(),
                store_id: None,
                subagent_of: None,
                cwd: "/tmp/proj".into(),
                agent_bin: "buran serve --acp".into(),
                state: SessionState::Live,
            })
            .await;
        let result = conn
            .send(buran_hub_client::protocol::HubRequest::ListSessions)
            .await
            .unwrap();
        assert_eq!(
            result["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["hub_id"] == "s1")
                .map(|s| s["hub_id"].clone()),
            Some(serde_json::json!("s1")),
            "live registry entry must appear: {result}"
        );

        // `session/cancel` for an unknown session answers promptly with a
        // JSON-RPC error (wired to the mux's cancel) — never a hang.
        let outcome = conn
            .send(buran_hub_client::protocol::HubRequest::Cancel {
                session_id: "missing".into(),
            })
            .await;
        assert!(
            outcome.is_err(),
            "unknown session cancel must error: {outcome:?}"
        );

        // Graceful shutdown removes the state record: the running task is
        // aborted here, so instead assert the record exists with a live
        // pid while the server runs, and that remove() clears it.
        let text = std::fs::read_to_string(&record).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["pid"], u64::from(std::process::id()));
        state_file::remove(Some(&record)).unwrap();
        drop(conn);
        task.abort();
    }
}
