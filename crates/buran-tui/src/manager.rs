//! Session manager (plan Task 5): owns every session entry and its
//! actor, drives actor events into Overview-visible status, and groups
//! entries by project cwd. Production builds sessions against a real
//! hub (`new`); tests inject mock transports (`with_transports`).

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::hub::HubProcess;
use crate::session_actor::{ActorEvent, SessionHandle};
use crate::transport::HttpAcpTransport;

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
}

/// Owns all sessions for one hub.
pub struct SessionManager {
    slots: Vec<SessionSlot>,
    focused: Option<usize>,
    /// Tagged actor events, drained by `poll_event`.
    events: mpsc::Receiver<(usize, ActorEvent)>,
    event_tx: mpsc::Sender<(usize, ActorEvent)>,
    /// Test seam: transports to consume per `start_session`. When empty
    /// and `hub_base` is set, start_session dials the hub instead.
    pending_transports: Vec<Arc<HttpAcpTransport>>,
    /// Production: the hub base URL; `start_session` dials it per
    /// session (one connection per session, ADR 0016).
    hub_base: Option<String>,
    /// Production: the hub (killed on `shutdown`/drop). Tests have none.
    hub: Option<HubProcess>,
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
        })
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
        }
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
        let transport = if let Some(t) = self.pending_transports.pop() {
            t
        } else if let Some(base) = self.hub_base.clone() {
            Arc::new(HttpAcpTransport::connect(&base).await?)
        } else {
            anyhow::bail!("no transport seam: neither test transports nor a hub base URL");
        };
        let index = self.slots.len();
        let (tx, mut rx) = mpsc::channel::<ActorEvent>(256);
        // Bridge the actor's untagged events into the manager's tagged
        // fan. Spawned before `start` so no event can race registration.
        let tag_tx = self.event_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                if tag_tx.send((index, ev)).await.is_err() {
                    return;
                }
            }
        });
        let started = SessionHandle::start(transport, cwd.clone(), initial_prompt, tx).await;
        let handle = match started {
            Ok(h) => h,
            Err(e) => {
                self.slots.push(SessionSlot {
                    entry: SessionEntry {
                        id: None,
                        title: None,
                        cwd,
                        status: SessionStatus::Error(format!("{e:#}")),
                    },
                    handle: None,
                });
                return Ok(());
            }
        };
        self.slots.push(SessionSlot {
            entry: SessionEntry {
                id: None,
                title: None,
                cwd,
                status: SessionStatus::Starting,
            },
            handle: Some(handle),
        });
        Ok(())
    }

    pub async fn kill(&mut self, index: usize) {
        if index < self.slots.len() {
            let slot = self.slots.remove(index);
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

    /// Drives exactly one tagged actor event into entry state. Returns
    /// the (index, event) pair for the UI, or None when the fan is
    /// closed (all actors gone).
    /// Sends a user prompt to the session at `index`. Turn-end arrives
    /// as the prompt's response frame, which the actor forwards as a
    /// `TurnEnded` event.
    pub fn prompt(&self, index: usize, text: &str) {
        eprintln!("MANAGER PROMPT idx={index}");
        if let Some(Some(handle)) = self.slots.get(index).map(|s| s.handle.as_ref()) {
            eprintln!("HANDLE SEND");
            handle.send(crate::session_actor::SessionCommand::Prompt(
                text.to_string(),
            ));
        }
    }

    pub async fn poll_event(&mut self) -> Option<(usize, ActorEvent)> {
        // Stale-slot events (the slot was killed, indexes shifted) are
        // skipped in a loop — recursion in async fn needs boxing.
        loop {
            let (index, event) = self.events.recv().await?;
            if self.slots.get(index).is_none() {
                // The slot was killed: its late events must not land on
                // the session that now occupies this index (review
                // finding #4).
                continue;
            }
            if let Some(slot) = self.slots.get_mut(index) {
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
                        if matches!(evt, crate::acp_client::ClientEvent::Question(_)) {
                            slot.entry.status = SessionStatus::AwaitingPermission;
                        } else {
                            slot.entry.status = SessionStatus::Streaming;
                        }
                    }
                    ActorEvent::TurnEnded => {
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
            }
            return Some((index, event));
        }
    }

    /// Snapshot for the Overview render.
    pub fn entries(&self) -> Vec<SessionEntry> {
        self.slots.iter().map(|s| s.entry.clone()).collect()
    }

    /// The id of the session at `index` (the UI routes prompts by it).
    pub fn session_id(&self, index: usize) -> Option<String> {
        self.slots.get(index).and_then(|s| s.entry.id.clone())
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
