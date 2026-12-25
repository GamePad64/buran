//! Session manager (plan Task 5): owns every session entry and its
//! actor, drives actor events into Overview-visible status, and groups
//! entries by project cwd. Production builds sessions against a real
//! hub (`new`); tests inject mock transports (`with_transports`).

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::hub::HubProcess;
use crate::session_actor::{ActorEvent, SessionHandle, StartMode};
use crate::transport::HttpAcpTransport;
use crate::ui::App;
use crate::view;

/// Overview-visible session status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStatus {
    /// `session/new` sent, no answer yet.
    Starting,
    /// Ready, no turn in flight.
    Idle,
    /// A turn is streaming.
    Streaming,
    /// The agent asked for permission; the user must enter the session.
    /// (Wired by the UI event loop in Task 7; the manager exposes it so
    /// Overview can badge it.)
    AwaitingPermission,
    /// A background session's turn finished and it waits for the user.
    /// Cleared by focusing.
    TurnDone,
    /// A connection- or request-level failure; carries the message.
    Error(String),
    /// Killed by the user.
    Dead,
}

/// One row of the Overview list.
#[derive(Debug, Clone)]
pub struct SessionEntry {
    /// The hub-minted session id; None until Ready.
    pub id: Option<String>,
    /// Display title: the rename if set, else the first user message
    /// (`session_title` rule shared with the picker via buran-core).
    pub title: Option<String>,
    /// The project directory this session runs in.
    pub cwd: PathBuf,
    pub status: SessionStatus,
}

struct SessionSlot {
    entry: SessionEntry,
    /// None when session/new failed before any actor existed: the row is
    /// Error-only and `kill` just removes it.
    handle: Option<SessionHandle>,
    /// The rich session view (transcript, input, question modal). The
    /// slot owns it: actor events land here via `poll_event`, and the
    /// multi loop renders the focused slot through `slot_view_mut`.
    view: App,
    /// The slot's identity across index shifts: a monotonic counter
    /// stamped at creation and captured by the event tag bridge. After
    /// `kill` removes a slot, its late events carry a stale generation
    /// and are dropped instead of landing on the shifted survivor.
    generation: u64,
}

/// Monotonic slot identity source (process-wide: identical values never
/// recur, so a stale event can never match a newer slot).
static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Builds a slot's initial view: status-bar data known at start (the cwd;
/// provider/model and context fill from protocol events).
fn view_app(cwd: &std::path::Path) -> App {
    App {
        session_info: Some(crate::ui::SessionInfo {
            cwd: cwd.to_path_buf(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Owns all sessions for one hub.
pub struct SessionManager {
    slots: Vec<SessionSlot>,
    focused: Option<usize>,
    /// Tagged actor events, drained by `poll_event`.
    events: mpsc::Receiver<(usize, u64, ActorEvent)>,
    event_tx: mpsc::Sender<(usize, u64, ActorEvent)>,
    /// Test seam: transports to consume per `start_session`. When empty
    /// and `hub_base` is set, start_session dials the hub instead.
    pending_transports: Vec<Arc<HttpAcpTransport>>,
    /// Production: the hub base URL; `start_session` dials it per
    /// session (one connection per session, ADR 0016).
    hub_base: Option<String>,
    /// Production: the hub (killed on `shutdown`/drop). Tests have none.
    hub: Option<HubProcess>,
    /// `--hub` attach mode: the external hub's socket. `start_session`
    /// refuses to dial (no HTTP base is derivable from a dialect socket);
    /// the startup-resume path goes through the hub client instead.
    attached_socket: Option<std::path::PathBuf>,
}

impl SessionManager {
    /// Production constructor: dials the hub once for wiring sanity and
    /// parks the hub process; sessions dial their own connections.
    pub async fn new(hub: HubProcess) -> anyhow::Result<Self> {
        let base = hub.base_url();
        HttpAcpTransport::connect(&base).await?;
        let (event_tx, events) = mpsc::channel(256);
        Ok(Self {
            slots: Vec::new(),
            focused: None,
            events,
            event_tx,
            pending_transports: Vec::new(),
            hub_base: Some(base),
            hub: Some(hub),
            attached_socket: None,
        })
    }

    /// Attach constructor (`--hub <socket>`): sessions dial an EXTERNAL
    /// hub the TUI does not own — no `HubProcess`, no kill on drop (the
    /// hub and its agent children outlive the TUI). Dials the locator
    /// once for wiring sanity (a wrong socket fails here, not at the
    /// first session); the per-session transports still use HTTP ACP.
    ///
    /// NOTE: the external-hub socket speaks the length-delimited JSON
    /// dialect (`buran_hub_client`), while `start_session` dials ACP
    /// over HTTP — the HTTP surface exists only on a `buran serve
    /// --listen` hub, which the locator's socket precedence does not
    /// carry (its state record holds a unix socket path only). The
    /// dial here is the wiring sanity check; a locator-launched hub
    /// without an HTTP listener fails the first session dial honestly
    /// (Error row), not silently.
    pub async fn attach_hub(socket: &std::path::Path) -> anyhow::Result<Self> {
        let (mut conn, _provenance) = buran_hub_client::locator::locate(Some(socket))
            .await
            .map_err(|e| anyhow::anyhow!("hub locate failed: {e}"))?;
        // Initialize completes the wiring check (registers capabilities
        // with the hub's delegator, same as acp_client's path).
        let _ = conn
            .send(buran_hub_client::protocol::HubRequest::Initialize {
                protocol_version: 1,
                client_capabilities: serde_json::json!({}),
            })
            .await
            .map_err(|e| anyhow::anyhow!("hub initialize failed: {e}"))?;
        let mut manager = Self::detached();
        manager.attached_socket = Some(socket.to_path_buf());
        Ok(manager)
    }

    /// Test seam: a manager without a HubProcess — tests own the hub
    /// lifecycle and dial via `set_hub_base`.
    pub fn detached() -> Self {
        let (event_tx, events) = mpsc::channel(256);
        Self {
            slots: Vec::new(),
            focused: None,
            events,
            event_tx,
            pending_transports: Vec::new(),
            hub_base: None,
            hub: None,
            attached_socket: None,
        }
    }

    /// Test seam: an attach-mode manager (socket recorded, no HTTP base)
    /// with pre-built (mock) transports — pins the attach-mode Error
    /// wording without a live hub.
    pub fn attach_sockets(sockets: Vec<std::path::PathBuf>) -> Self {
        let mut manager = Self::with_transports(Vec::new());
        manager.attached_socket = sockets.first().cloned();
        manager
    }

    /// Test seam: manage sessions over pre-built (mock) transports.
    pub fn with_transports(transports: Vec<Arc<HttpAcpTransport>>) -> Self {
        let (event_tx, events) = mpsc::channel(256);
        Self {
            slots: Vec::new(),
            focused: None,
            events,
            event_tx,
            pending_transports: transports,
            hub_base: None,
            hub: None,
            attached_socket: None,
        }
    }

    /// Production dial: start_session creates its own connection to the
    /// hub (per-session isolation, ADR 0016). Tests inject transports
    /// instead and never call this.
    pub fn set_hub_base(&mut self, base: String) {
        self.hub_base = Some(base);
    }

    /// Test seam: add one transport to the pool `start_session` pops
    /// from (LIFO — mind the order when a test indexes entries).
    pub fn push_test_transport(&mut self, transport: Arc<HttpAcpTransport>) {
        self.pending_transports.push(transport);
    }

    /// Starts one session: its own connection, `session/new { cwd }`,
    /// registered as `Starting`; the actor drives status from there.
    /// A rejection (bad cwd, hub error) surfaces as an `Error` row —
    /// never a dropped attempt (Review Focus #4).
    pub async fn start_session(
        &mut self,
        cwd: PathBuf,
        initial_prompt: Option<String>,
    ) -> anyhow::Result<()> {
        self.start_slot(cwd, initial_prompt, StartMode::New).await
    }

    /// Resumes a stored session: its own connection, `session/load
    /// { sessionId }` as the actor's FIRST request. Replayed user turns
    /// arrive as `UserMessageChunk` notifications and land in the slot's
    /// view as user-styled entries (same event path as live turns). A hub
    /// rejection ("session 'x' is already live", unknown id) surfaces as
    /// an `Error` row carrying the message — never a silent empty tab
    /// (Review Focus 4). `cwd` is this TUI's working directory: it is
    /// recorded on the slot (and pinned by the agent's project check).
    pub async fn load_session(&mut self, store_id: &str, cwd: PathBuf) -> anyhow::Result<()> {
        self.start_slot(cwd, None, StartMode::Load(store_id.to_string()))
            .await
    }

    /// Fork a stored session (copy-on-start): the hub spawns the child
    /// with `--fork <source transcript id>`; the slot's session id is
    /// the fork's own (the hub mints it), the source stays untouched.
    pub async fn fork_session(&mut self, store_id: &str, cwd: PathBuf) -> anyhow::Result<()> {
        self.start_slot(cwd, None, StartMode::Fork(store_id.to_string()))
            .await
    }

    /// Shared slot machinery for `start_session`/`load_session`: dial a
    /// transport, spawn the actor with the given first-request mode, and
    /// register the slot (`Error` row on an immediate rejection).
    async fn start_slot(
        &mut self,
        cwd: PathBuf,
        initial_prompt: Option<String>,
        mode: StartMode,
    ) -> anyhow::Result<()> {
        // Transport failures BEFORE any slot exists (attach-mode
        // limitation, unreachable hub) must still land in an Error row —
        // never abort the loop or leave a silent empty tab (Review
        // Focus 4), so they funnel through the same slot-creation path
        // as actor-level `start` failures below.
        let transport: anyhow::Result<Arc<HttpAcpTransport>> =
            if let Some(t) = self.pending_transports.pop() {
                Ok(t)
            } else {
                match self.hub_base.clone() {
                    Some(base) => HttpAcpTransport::connect(&base).await.map(Arc::new),
                    None if self.attached_socket.is_some() => Err(anyhow::anyhow!(
                        "attach mode cannot open new or resumed sessions yet: an external hub \
                         speaks the socket dialect, not ACP-over-HTTP; run the TUI without \
                         --hub to spawn an HTTP hub"
                    )),
                    None => Err(anyhow::anyhow!(
                        "no transport seam: neither test transports nor a hub base URL"
                    )),
                }
            };
        let transport = match transport {
            Ok(t) => t,
            Err(e) => {
                self.slots.push(SessionSlot {
                    entry: SessionEntry {
                        id: None,
                        title: None,
                        cwd: cwd.clone(),
                        status: SessionStatus::Error(format!("{e:#}")),
                    },
                    handle: None,
                    view: view_app(&cwd),
                    generation: next_generation(),
                });
                return Ok(());
            }
        };
        let index = self.slots.len();
        // The slot's identity is stamped here and captured by the tag
        // bridge: every event this actor emits carries it, and events
        // whose generation no longer matches the slot at `index` are
        // stale (killed-slot residue after an index shift).
        let generation = next_generation();
        let (tx, mut rx) = mpsc::channel::<ActorEvent>(256);
        // Bridge the actor's untagged events into the manager's tagged
        // fan. Spawned before `start` so no event can race registration.
        let tag_tx = self.event_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                if tag_tx.send((index, generation, ev)).await.is_err() {
                    return;
                }
            }
        });
        let started = SessionHandle::start(transport, cwd.clone(), initial_prompt, tx, mode).await;
        let handle = match started {
            Ok(h) => h,
            Err(e) => {
                self.slots.push(SessionSlot {
                    entry: SessionEntry {
                        id: None,
                        title: None,
                        cwd: cwd.clone(),
                        status: SessionStatus::Error(format!("{e:#}")),
                    },
                    handle: None,
                    view: view_app(&cwd),
                    generation,
                });
                return Ok(());
            }
        };
        self.slots.push(SessionSlot {
            entry: SessionEntry {
                id: None,
                title: None,
                cwd: cwd.clone(),
                status: SessionStatus::Starting,
            },
            handle: Some(handle),
            view: view_app(&cwd),
            generation,
        });
        Ok(())
    }

    /// The focused slot's rich view, for rendering.
    pub fn slot_view(&self, index: usize) -> Option<&App> {
        self.slots.get(index).map(|s| &s.view)
    }

    /// Mutable access to the focused slot's view (key routing, drawing).
    pub fn slot_view_mut(&mut self, index: usize) -> Option<&mut App> {
        self.slots.get_mut(index).map(|s| &mut s.view)
    }

    pub async fn kill(&mut self, index: usize) {
        // Rust 1.101: `try_remove` folds the bounds check into the
        // removal, so an out-of-range index is `None`, not a panic.
        if let Some(slot) = self.slots.try_remove(index) {
            if let Some(h) = slot.handle {
                h.kill().await;
            }
            if self.focused == Some(index) {
                self.focused = None;
            } else if let Some(f) = self.focused
                && f > index
            {
                self.focused = Some(f - 1);
            }
        }
    }

    pub fn rename(&mut self, index: usize, title: String) {
        if let Some(slot) = self.slots.get_mut(index) {
            slot.entry.title = Some(title);
        }
    }

    pub fn focused(&self) -> Option<usize> {
        self.focused
    }

    /// Focuses a session; clears its TurnDone badge (the user answered
    /// by showing up).
    pub fn set_focused(&mut self, index: Option<usize>) {
        self.focused = index;
        if let Some(i) = index
            && let Some(slot) = self.slots.get_mut(i)
            && slot.entry.status == SessionStatus::TurnDone
        {
            slot.entry.status = SessionStatus::Idle;
        }
    }

    /// Sends a user prompt to the session at `index`. Turn-end arrives
    /// as the prompt's response frame, which the actor forwards as a
    /// `TurnEnded` event. The view flips to streaming immediately: the
    /// turn is client-visible state, same as single mode's TurnHandle.
    pub fn prompt(&mut self, index: usize, text: &str) {
        if let Some(slot) = self.slots.get_mut(index)
            && let Some(handle) = slot.handle.as_ref()
        {
            slot.view.streaming = true;
            handle.send(crate::session_actor::SessionCommand::Prompt(
                text.to_string(),
            ));
        }
    }

    /// Cancels the in-flight turn at `index` (`session/cancel` via the
    /// actor's existing Cancel command).
    pub fn cancel(&self, index: usize) {
        if let Some(Some(handle)) = self.slots.get(index).map(|s| s.handle.as_ref()) {
            handle.send(crate::session_actor::SessionCommand::Cancel);
        }
    }

    /// Drives exactly one tagged actor event into entry state: resolves
    /// the owning slot by generation, applies it to the entry and the
    /// rich view, and returns (current index, event) for the UI — or
    /// None when the fan is closed (all actors gone).
    pub async fn poll_event(&mut self) -> Option<(usize, ActorEvent)> {
        // Stale-slot events (the slot was killed) are skipped in a loop —
        // recursion in async fn needs boxing.
        loop {
            let (_tag_index, generation, event) = self.events.recv().await?;
            // Resolve the slot by GENERATION, not by the captured index:
            // a kill removes a slot and shifts survivors down, but the
            // survivors' bridges keep stamping the index from creation
            // time. Generation is per-slot identity, so it routes
            // correctly after any shift; events whose generation matches
            // no slot are killed-slot residue and dropped. A linear scan
            // over a handful of slots is simpler than maintaining a
            // generation→index map on every push/remove.
            let Some(index) = self.slots.iter().position(|s| s.generation == generation) else {
                continue;
            };
            let slot = &mut self.slots[index];
            match &event {
                ActorEvent::Ready { session_id } => {
                    slot.entry.id = Some(session_id.clone());
                    if slot.entry.status == SessionStatus::Starting {
                        slot.entry.status = SessionStatus::Idle;
                    }
                }
                ActorEvent::Client(evt) => {
                    // A permission question badges the row; the modal
                    // opens only when the user focuses the session
                    // (the multi loop owns that policy).
                    let is_question = matches!(evt, crate::acp_client::ClientEvent::Question(_));
                    // The rich view ingests the same events the single
                    // loop does (Task 1's seam); the modal lives in the
                    // slot's App. The event is cloned in (both halves
                    // are `Clone`): the UI loop still needs it returned.
                    view::apply_client_event(&mut slot.view, evt.clone());
                    // Streaming flips true only while a turn can be in
                    // flight: a straggler notification after TurnEnded
                    // must not permanently re-badge a finished session.
                    if is_question {
                        slot.entry.status = SessionStatus::AwaitingPermission;
                    } else if slot.view.streaming {
                        slot.entry.status = SessionStatus::Streaming;
                    }
                }
                ActorEvent::TurnEnded => {
                    slot.view.streaming = false;
                    // Focused sessions stay Idle (the user is
                    // watching); background ones badge TurnDone
                    // until visited.
                    slot.entry.status = if self.focused == Some(index) {
                        SessionStatus::Idle
                    } else {
                        SessionStatus::TurnDone
                    };
                }
                ActorEvent::Failed(why) => {
                    slot.entry.status = SessionStatus::Error(why.clone());
                }
            }
            // The UI loop works in CURRENT index space (tabs, cursor);
            // resolve at delivery so post-kill shifts are already
            // applied.
            return Some((index, event));
        }
    }

    /// Snapshot for the Overview render.
    pub fn entries(&self) -> Vec<SessionEntry> {
        self.slots.iter().map(|s| s.entry.clone()).collect()
    }

    /// Overview grouping: sessions by project cwd, groups sorted.
    pub fn groups_by_project(&self) -> Vec<(PathBuf, Vec<usize>)> {
        let mut groups: Vec<(PathBuf, Vec<usize>)> = Vec::new();
        for (i, slot) in self.slots.iter().enumerate() {
            match groups.iter_mut().find(|(c, _)| c == &slot.entry.cwd) {
                Some((_, idxs)) => idxs.push(i),
                None => groups.push((slot.entry.cwd.clone(), vec![i])),
            }
        }
        groups.sort_by(|a, b| a.0.cmp(&b.0));
        groups
    }

    /// Kills every session and the hub.
    pub async fn shutdown(mut self) {
        for slot in self.slots.drain(..) {
            if let Some(h) = slot.handle {
                h.kill().await;
            }
        }
        drop(self.hub.take()); // HubProcess::drop kills the child
    }
}
