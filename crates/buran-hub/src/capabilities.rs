//! Client-side capability delegation (fs/terminal). The hub declares
//! fs/terminal capabilities to a spawned agent only when it can actually
//! honor them: either the owner client, or the longest-connected capable
//! subscriber, is attached. When the agent then asks `fs/read_text_file`,
//! `fs/write_text_file`, or `terminal/create`, the [`Delegator`] forwards
//! the request to that chain — one attempt per client, 5 s timeout each,
//! moving down the chain on timeout or error.
//!
//! Routing order: the owner first (the editor that started the session is
//! the natural fs authority), then capable subscribers in
//! longest-connected-first order (registration sequence). A client that
//! disconnects ([`Delegator::client_gone`]) leaves the chain immediately,
//! so delegation survives the owner disconnecting as long as another
//! capable subscriber remains.
//!
//! Honest advertisement: [`advertise`] builds the `ClientCapabilities`
//! the hub sends in the agent's `initialize` — fs/terminal only when a
//! delegate exists. Terminal has no bundled fallback, so it is withheld
//! outright with no terminal-capable client. When no fs delegate exists,
//! the agent falls back to its own bundled fs MCP server (the buran-core
//! config line), which the hub enables at spawn time instead of
//! advertising fs.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agent_client_protocol::v1::schema::{ClientCapabilities, FileSystemCapabilities};

/// Ceiling on one client's attempt; a slower (or dead) client just moves
/// the request down the chain.
pub const DELEGATION_TIMEOUT: Duration = Duration::from_secs(5);

/// The subset of client capabilities the hub delegates for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClientCaps {
    /// Client can answer `fs/read_text_file` / `fs/write_text_file`.
    pub fs: bool,
    /// Client can answer `terminal/create`.
    pub terminal: bool,
}

/// Errors delegation raises to the caller (the agent-facing request path).
#[derive(Debug, thiserror::Error)]
pub enum DelegationError {
    #[error("no capable client connected to delegate to")]
    NoDelegate,
    #[error("every delegate failed; last error: {0}")]
    Failed(String),
}

/// The per-client transport the delegator calls: given the JSON-RPC method
/// name and params, produces the result payload (file contents for reads,
/// terminal output for creates) or an error string. The hub connection
/// layer binds real responders; tests bind fakes.
pub type Responder = Arc<
    dyn Fn(&str, &serde_json::Value) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

struct ClientEntry {
    caps: ClientCaps,
    is_owner: bool,
    /// Registration order; lower = connected longer. Drives the fallback
    /// order after the owner.
    seq: u64,
    responder: Responder,
}

/// The default responder for clients registered without an explicit
/// transport: always fails, which simply moves the attempt down the chain.
fn unbound_responder(
    method: &str,
    _params: &serde_json::Value,
) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> {
    let message = format!("no transport bound for {method}");
    Box::pin(async move { Err(message) })
}

/// Routes agent fs/terminal requests to capable attached clients.
#[derive(Default)]
pub struct Delegator {
    clients: StdMutex<HashMap<String, ClientEntry>>,
    seq: AtomicU64,
}

impl Delegator {
    pub fn new() -> Self {
        Self::default()
    }

    /// A delegator standing in for the bundled fs fallback: fs-capable,
    /// terminal-incapable, with no live clients. Used ONLY to build the
    /// advertised capability set when the hub enables the agent's bundled
    /// fs MCP fallback — the agent itself serves the requests, so no
    /// responder is ever bound.
    pub fn fs_fallback() -> Self {
        let d = Self::new();
        d.clients.lock().unwrap().insert(
            "bundled-fs-fallback".to_string(),
            ClientEntry {
                caps: ClientCaps {
                    fs: true,
                    terminal: false,
                },
                is_owner: false,
                seq: 0,
                responder: Arc::new(unbound_responder),
            },
        );
        d
    }

    /// Record a connected client's capabilities. `is_owner` flags the
    /// session-owning editor; the owner heads every delegation chain.
    pub async fn register(&self, client: &str, caps: ClientCaps, is_owner: bool) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        self.clients.lock().unwrap().insert(
            client.to_string(),
            ClientEntry {
                caps,
                is_owner,
                seq,
                responder: Arc::new(unbound_responder),
            },
        );
    }

    /// Bind the connection transport used to actually reach `client`
    /// (hub→client `fs/*` JSON-RPC). Replaces any previous binding.
    pub async fn set_responder(&self, client: &str, responder: Responder) {
        if let Some(entry) = self.clients.lock().unwrap().get_mut(client) {
            entry.responder = responder;
        }
    }

    /// Register with a bound responder in one step: the attach bridge and
    /// the hub's own connection loop know the transport at registration
    /// time, and an unbound window would fail delegation attempts that the
    /// connected client could have answered.
    pub async fn register_with_responder(
        &self,
        client: &str,
        caps: ClientCaps,
        is_owner: bool,
        responder: Responder,
    ) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        self.clients.lock().unwrap().insert(
            client.to_string(),
            ClientEntry {
                caps,
                is_owner,
                seq,
                responder,
            },
        );
    }

    /// Flag `client` as the session owner (the connection that created the
    /// session); the owner heads every delegation chain.
    pub async fn set_owner(&self, client: &str) {
        if let Some(entry) = self.clients.lock().unwrap().get_mut(client) {
            entry.is_owner = true;
        }
    }

    /// Drop a disconnected client from every chain.
    pub async fn client_gone(&self, client: &str) {
        self.clients.lock().unwrap().remove(client);
    }

    /// Whether some attached client can serve fs requests (drives the fs
    /// capability advertised to agents).
    pub fn has_fs_delegate(&self) -> bool {
        self.clients
            .lock()
            .unwrap()
            .values()
            .any(|entry| entry.caps.fs)
    }

    /// Whether some attached client can serve terminal requests.
    pub fn has_terminal_delegate(&self) -> bool {
        self.clients
            .lock()
            .unwrap()
            .values()
            .any(|entry| entry.caps.terminal)
    }

    /// Candidates in routing order: the owner first, then everyone else by
    /// registration (longest-connected) order, filtered to `want`.
    fn chain(&self, want: impl Fn(&ClientCaps) -> bool) -> Vec<Responder> {
        let clients = self.clients.lock().unwrap();
        let mut entries: Vec<(&String, &ClientEntry)> =
            clients.iter().filter(|(_, e)| want(&e.caps)).collect();
        entries.sort_by(|a, b| b.1.is_owner.cmp(&a.1.is_owner).then(a.1.seq.cmp(&b.1.seq)));
        entries
            .into_iter()
            .map(|(_, e)| e.responder.clone())
            .collect()
    }

    /// Try each candidate in order, `DELEGATION_TIMEOUT` per attempt.
    ///
    /// The chain is snapshotted before the first attempt: a client removed
    /// by `client_gone` mid-attempt may still win if its responder
    /// completes after the removal. Benign — the client served the request
    /// before disconnecting; its answer is simply the one we got.
    async fn delegate(
        &self,
        method: &str,
        params: serde_json::Value,
        want: impl Fn(&ClientCaps) -> bool,
    ) -> Result<String, DelegationError> {
        let chain = self.chain(want);
        if chain.is_empty() {
            return Err(DelegationError::NoDelegate);
        }
        let mut last_error = String::new();
        for responder in chain {
            match tokio::time::timeout(DELEGATION_TIMEOUT, responder(method, &params)).await {
                Ok(Ok(payload)) => return Ok(payload),
                Ok(Err(error)) => last_error = error,
                Err(_elapsed) => last_error = format!("{method} timed out"),
            }
        }
        Err(DelegationError::Failed(last_error))
    }

    /// Serve the agent's `fs/read_text_file` by delegation.
    pub async fn fs_read(&self, session_id: &str, path: &str) -> Result<String, DelegationError> {
        self.delegate(
            "fs/read_text_file",
            serde_json::json!({ "sessionId": session_id, "path": path }),
            |caps| caps.fs,
        )
        .await
    }

    /// Serve the agent's `fs/write_text_file` by delegation.
    pub async fn fs_write(
        &self,
        session_id: &str,
        path: &str,
        contents: &str,
    ) -> Result<(), DelegationError> {
        self.delegate(
            "fs/write_text_file",
            serde_json::json!({ "sessionId": session_id, "path": path, "content": contents }),
            |caps| caps.fs,
        )
        .await
        .map(|_| ())
    }

    /// Serve the agent's `terminal/create` by delegation. Terminal has no
    /// fallback: with no terminal-capable client this is `NoDelegate`, and
    /// `advertise` must have withheld the capability in that configuration.
    pub async fn terminal_create(
        &self,
        session_id: &str,
        command: &str,
    ) -> Result<String, DelegationError> {
        self.delegate(
            "terminal/create",
            serde_json::json!({ "sessionId": session_id, "command": command }),
            |caps| caps.terminal,
        )
        .await
    }
}

/// The capabilities the hub declares about itself when initializing a
/// spawned agent: fs read/write and terminal ONLY when a delegate exists
/// to honor them. The hub is the client on this connection, so anything it
/// advertises it must answer — advertising an unanswerable capability
/// would hang the agent mid-turn.
pub fn advertise(delegator: &Delegator) -> ClientCapabilities {
    let fs = delegator.has_fs_delegate();
    ClientCapabilities::new()
        .fs(FileSystemCapabilities::new()
            .read_text_file(fs)
            .write_text_file(fs))
        .terminal(delegator.has_terminal_delegate())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(fs: bool, terminal: bool) -> ClientCaps {
        ClientCaps { fs, terminal }
    }

    /// A responder returning a fixed payload.
    fn fixed(payload: &'static str) -> Responder {
        Arc::new(move |_method: &str, _params: &serde_json::Value| {
            Box::pin(async move { Ok(payload.to_string()) })
                as Pin<Box<dyn Future<Output = _> + Send>>
        })
    }

    /// A responder that always errors.
    fn failing(message: &'static str) -> Responder {
        Arc::new(move |_method: &str, _params: &serde_json::Value| {
            Box::pin(async move { Err(message.to_string()) })
                as Pin<Box<dyn Future<Output = _> + Send>>
        })
    }

    #[tokio::test]
    async fn fs_delegation_survives_owner_disconnect() {
        let d = Delegator::new();
        d.register("c1", caps(true, false), true).await;
        d.register("c2", caps(true, false), false).await;
        d.set_responder("c2", fixed("contents")).await;
        d.client_gone("c1").await;
        let contents = d.fs_read("s1", "/p/a.txt").await.unwrap();
        assert_eq!(contents, "contents");
    }

    #[tokio::test]
    async fn no_capable_subscriber_is_no_delegate() {
        let d = Delegator::new();
        d.register("c1", caps(false, true), true).await;
        let error = d.fs_read("s1", "/p").await.unwrap_err();
        assert!(matches!(error, DelegationError::NoDelegate));
    }

    #[tokio::test]
    async fn empty_chain_is_no_delegate() {
        let d = Delegator::new();
        assert!(matches!(
            d.fs_read("s1", "/p").await.unwrap_err(),
            DelegationError::NoDelegate
        ));
    }

    #[tokio::test]
    async fn owner_heads_the_chain_then_longest_connected() {
        // Order: c1 (subscriber, seq 1) before c2 (subscriber, seq 2);
        // neither is the owner — the owner c0 fails, then c1 answers.
        let d = Delegator::new();
        d.register("c0", caps(true, false), true).await;
        d.register("c1", caps(true, false), false).await;
        d.register("c2", caps(true, false), false).await;
        d.set_responder("c0", failing("owner broken")).await;
        d.set_responder("c1", fixed("from c1")).await;
        d.set_responder("c2", fixed("from c2")).await;
        let contents = d.fs_read("s1", "/p").await.unwrap();
        assert_eq!(contents, "from c1");
    }

    #[tokio::test]
    async fn all_delegates_failing_is_failed_with_last_error() {
        let d = Delegator::new();
        d.register("c1", caps(true, false), true).await;
        d.set_responder("c1", failing("disk exploded")).await;
        let error = d.fs_read("s1", "/p").await.unwrap_err();
        assert!(
            matches!(&error, DelegationError::Failed(m) if m.contains("disk exploded")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn terminal_delegation_routes_only_terminal_capable_clients() {
        let d = Delegator::new();
        d.register("fs-only", caps(true, false), true).await;
        d.register("term", caps(false, true), false).await;
        d.set_responder("term", fixed("output")).await;
        assert_eq!(d.terminal_create("s1", "ls").await.unwrap(), "output");
    }

    #[tokio::test]
    async fn write_delegation_sends_contents() {
        let d = Delegator::new();
        d.register("c1", caps(true, false), true).await;
        let seen = Arc::new(StdMutex::new(String::new()));
        let seen_for_resp = Arc::clone(&seen);
        d.set_responder(
            "c1",
            Arc::new(move |_method: &str, params: &serde_json::Value| {
                let seen = Arc::clone(&seen_for_resp);
                let content = params["content"].as_str().unwrap_or("").to_string();
                Box::pin(async move {
                    *seen.lock().unwrap() = content;
                    Ok("{}".to_string())
                }) as Pin<Box<dyn Future<Output = _> + Send>>
            }),
        )
        .await;
        d.fs_write("s1", "/p", "hello").await.unwrap();
        assert_eq!(*seen.lock().unwrap(), "hello");
    }

    #[test]
    fn advertise_is_honest_without_delegates() {
        let d = Delegator::new();
        let advertised = advertise(&d);
        assert!(!advertised.fs.read_text_file);
        assert!(!advertised.fs.write_text_file);
        assert!(!advertised.terminal);
    }

    #[test]
    fn advertise_fs_only_when_delegate_exists() {
        let d = Delegator::new();
        // A terminal-capable-only client must not light up fs.
        d.register_blocking("c1", caps(false, true), true);
        let advertised = advertise(&d);
        assert!(!advertised.fs.read_text_file);
        assert!(advertised.terminal);

        // An fs-capable delegate lights fs up.
        d.register_blocking("c2", caps(true, false), false);
        let advertised = advertise(&d);
        assert!(advertised.fs.read_text_file);
        assert!(advertised.fs.write_text_file);
        assert!(advertised.terminal);
    }

    impl Delegator {
        /// Sync registration for sync tests (same bookkeeping as
        /// [`Delegator::register`], without the unused `async`).
        fn register_blocking(&self, client: &str, caps: ClientCaps, is_owner: bool) {
            let seq = self.seq.fetch_add(1, Ordering::Relaxed);
            self.clients.lock().unwrap().insert(
                client.to_string(),
                ClientEntry {
                    caps,
                    is_owner,
                    seq,
                    responder: Arc::new(unbound_responder),
                },
            );
        }
    }

    #[test]
    fn advertised_capabilities_cover_fs_and_terminal_when_capable() {
        let d = Delegator::new();
        d.register_blocking("c1", caps(true, true), true);
        let caps = advertise(&d);
        assert!(caps.fs.read_text_file);
        assert!(caps.fs.write_text_file);
        assert!(caps.terminal);
    }
}
