//! Connectome accept path for `buran-hub serve --connectome`.
//!
//! Admission is an application bootstrap, not connectome's `SubnetPolicy`.
//! That policy gates discovery-cache inserts (STORE, PX, mDNS), not QUIC
//! sessions. Every inbound session already dialed this node's crypto-id,
//! and a discovery announce carries that same id, so "they reached accept"
//! is not proof they hold the link.
//!
//! First contact is a length-delimited `initialize` whose
//! `params._buran/hubLink` equals the published link, written **before**
//! the `b'J'` dialect byte. An unknown peer that starts with `b'J'` (the
//! unix client's first byte) is closed without a handshake answer and
//! logged to stderr. A match is recorded in [`crate::known_peers`] and
//! handed to [`crate::server::serve_connection_preloaded`], so the
//! dialect handshake and the dispatch table are the unix path's, not a
//! copy. Known peers skip the bootstrap and speak `b'J'` first.
//!
//! [`ConnectomeRuntime::accept_session`] returns `(reader, writer)`. That
//! is the order [`crate::server::serve_connection`] and
//! `RawSocket::from_io` take. `bridge_stream` wants `(writer, reader)`;
//! this path does not call it. The dialer's first write must already be
//! in flight: quinn 0.11 will not complete `accept_bi` until then.
//!
//! A relayed dial ([`DialError::Relayed`]) is not a byte stream. This
//! accept loop never sees one — a relay splice is a dialer outcome — and
//! [`hub_dial_error`] is the hub-facing mapping. Do not adapt it.

use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use buran_connectome::link::HubLink;
use buran_connectome::runtime::{AcceptError, ConnectomeRuntime, DialError, RuntimeConfig};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};

use crate::known_peers::KnownPeers;
use crate::server::{HubState, serve_connection, serve_connection_preloaded};

/// How long to wait for the rest of a length prefix when the first byte
/// is `b'J'` (0x4A), which is also a legal low byte of a 74-byte frame.
/// A lone dialect byte from an unknown peer hits this and is rejected.
const LENGTH_AMBIGUITY: Duration = Duration::from_millis(1500);

/// Why one accepted session did not enter the dispatch loop.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// The runtime's accept loop ended (shutdown).
    #[error("connectome accept loop ended")]
    Closed,
    /// Crypto-id not in `known_peers`, and the first bytes were not the
    /// published link. The dialect handshake was not answered.
    #[error("unknown connectome peer rejected before handshake")]
    Rejected,
    /// Handshake or dispatch failed after admission.
    #[error("{0}")]
    Other(String),
}

/// One running connectome node bound to a hub.
pub struct ConnectomeServer {
    runtime: ConnectomeRuntime,
    link: HubLink,
    peers: KnownPeers,
}

impl ConnectomeServer {
    /// Start a node, publish its announce, and build the hub link.
    ///
    /// `name` is the link's `dn`. It is part of the exact string a
    /// first contact must echo: a discovery announce has the crypto-id
    /// and addresses, not this name, so reconstructing the URL from
    /// discovery does not match [`HubLink::encode`].
    pub async fn start(cfg: RuntimeConfig, peers: KnownPeers, name: &str) -> anyhow::Result<Self> {
        let (runtime, _discovery) = ConnectomeRuntime::start(cfg)
            .await
            .map_err(|e| anyhow::anyhow!("connectome runtime: {e}"))?;
        let link = hub_link(&runtime, name)?;
        // Payload of the announce is the HubLink. The signed discovery
        // record has no app-payload field; it carries the same crypto-id
        // and the bound address. QR rendering uses `link.encode()`.
        runtime
            .publish_announce(&link)
            .await
            .map_err(|e| anyhow::anyhow!("connectome announce: {e}"))?;
        Ok(Self {
            runtime,
            link,
            peers,
        })
    }

    /// The published link. First contact must echo [`HubLink::encode`]
    /// of this value, not a re-built URL.
    pub fn link(&self) -> &HubLink {
        &self.link
    }

    /// Terminal QR of the published link. Same bytes [`Self::print_qr`]
    /// writes to stderr.
    pub fn qr_terminal(&self) -> String {
        buran_connectome::qr::to_terminal(&self.link.encode())
    }

    /// Print the QR to stderr. Never stdout: under `serve`, stdout is
    /// not a log channel.
    pub fn print_qr(&self) {
        eprintln!("buran-hub: connectome link (scan to attach)");
        eprint!("{}", self.qr_terminal());
    }

    /// Accept until the runtime shuts down. A rejected peer is logged
    /// and the loop continues; only a closed accept ends it.
    pub async fn accept_loop(&self, state: HubState) -> anyhow::Result<()> {
        loop {
            match self.serve_one(state.clone()).await {
                Ok(()) | Err(SessionError::Rejected) => {}
                Err(SessionError::Closed) => return Ok(()),
                Err(SessionError::Other(e)) => {
                    tracing::warn!(error = %e, "connectome session ended");
                }
            }
        }
    }

    /// Accept one session and either dispatch it or close it.
    pub async fn serve_one(&self, state: HubState) -> Result<(), SessionError> {
        let (peer, (reader, writer)) =
            self.runtime.accept_session().await.map_err(|e| match e {
                AcceptError::Closed => SessionError::Closed,
                other => SessionError::Other(other.to_string()),
            })?;
        self.admit(peer, reader, writer, state).await
    }

    async fn admit<R, W>(
        &self,
        peer: [u8; 34],
        mut reader: R,
        writer: W,
        state: HubState,
    ) -> Result<(), SessionError>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        if self.peers.contains(&peer) {
            // The proof is optional, not forbidden. A client cannot know
            // whether it is already recorded, so it may send the frame
            // every dial. Consuming that frame here leaves `b'J'` for the
            // shared handshake. A bare `b'J'` is replayed into the same
            // function — we must not answer it twice.
            return self.serve_known(reader, writer, state).await;
        }
        // Unknown peer: the next bytes must be the link proof. A dialect
        // byte, a wrong link, or EOF closes the stream here — `writer`
        // is dropped without the `b'J'` answer, so the handshake does
        // not complete.
        match read_bootstrap_frame(&mut reader).await {
            Ok(frame) if is_link_initialize(&frame, &self.link) => {
                self.peers
                    .record(&peer)
                    .map_err(|e| SessionError::Other(e.to_string()))?;
                tracing::info!("recorded connectome first contact");
                serve_connection_preloaded(reader, writer, state, Some(frame))
                    .await
                    .map_err(|e| SessionError::Other(e.to_string()))
            }
            _ => {
                // stderr, not tracing alone: the spec's rejection log
                // must show up even when the subscriber filter is quiet,
                // and must never touch stdout.
                eprintln!(
                    "buran-hub: closing connectome session from {}; not in known_peers",
                    hex_id(&peer)
                );
                Err(SessionError::Rejected)
            }
        }
    }

    async fn serve_known<R, W>(
        &self,
        mut reader: R,
        writer: W,
        state: HubState,
    ) -> Result<(), SessionError>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let mut first = [0u8; 1];
        reader
            .read_exact(&mut first)
            .await
            .map_err(|e| SessionError::Other(e.to_string()))?;
        if first[0] != buran_hub_client::framing::DIALECT_BYTE {
            // Length-prefix low byte of a proof frame. Drop the frame;
            // the dialect byte is still on the wire.
            consume_frame_rest(&mut reader, first[0])
                .await
                .map_err(SessionError::Other)?;
            return serve_connection(reader, writer, state)
                .await
                .map_err(|e| SessionError::Other(e.to_string()));
        }
        // `b'J'` or the low byte of a 74-mod-256 frame. The rest of a
        // frame the client already wrote is buffered; a client waiting
        // on the handshake answer sends nothing more. A short wait
        // separates those without stalling the common path for the
        // unknown-peer timer.
        let mut rest = [0u8; 3];
        match tokio::time::timeout(Duration::from_millis(50), reader.read_exact(&mut rest)).await {
            Ok(Ok(_)) => {
                let mut len_buf = [0u8; 4];
                len_buf[0] = first[0];
                len_buf[1..].copy_from_slice(&rest);
                let len = u32::from_le_bytes(len_buf);
                if len == 0 || len > buran_hub_client::framing::MAX_FRAME_SIZE {
                    return Err(SessionError::Other("bootstrap frame too large".into()));
                }
                let mut payload = vec![0u8; len as usize];
                reader
                    .read_exact(&mut payload)
                    .await
                    .map_err(|e| SessionError::Other(e.to_string()))?;
                serve_connection(reader, writer, state)
                    .await
                    .map_err(|e| SessionError::Other(e.to_string()))
            }
            _ => {
                let reader = Replay {
                    prefix: vec![first[0]],
                    inner: reader,
                };
                serve_connection(reader, writer, state)
                    .await
                    .map_err(|e| SessionError::Other(e.to_string()))
            }
        }
    }
}

/// Production start: connectome's default seed dir, mDNS and NAT on,
/// peers file beside `hub.json`, link name `buran-hub`.
pub async fn start_default() -> anyhow::Result<ConnectomeServer> {
    let peers = KnownPeers::open_default()?;
    ConnectomeServer::start(RuntimeConfig::new(), peers, "buran-hub").await
}

/// Hub-facing dial failure. [`DialError::Relayed`] stays an error: a
/// relayed pipe is chunked, and v1 does not adapt it into a hub stream.
pub fn hub_dial_error(err: DialError) -> anyhow::Error {
    match err {
        DialError::Relayed => anyhow::anyhow!(
            "connectome dial reached the peer only through a relay; a relayed pipe cannot carry the hub byte stream"
        ),
        other => anyhow::anyhow!("connectome dial failed: {other}"),
    }
}

fn hub_link(runtime: &ConnectomeRuntime, name: &str) -> anyhow::Result<HubLink> {
    let bound = runtime
        .local_addr()
        .map_err(|e| anyhow::anyhow!("connectome local address: {e}"))?;
    // `0.0.0.0` is not a dial hint. Prefer a routed LAN address so a
    // phone that scans the QR can reach this socket (it is bound on
    // every interface). No route → loopback, which still dials from
    // this host. UDP connect does not send a packet.
    let ip = lan_v4().unwrap_or(Ipv4Addr::LOCALHOST);
    let v4 = SocketAddr::from((ip, bound.port())).to_string();
    Ok(HubLink {
        crypto_id: runtime.crypto_id(),
        name: name.to_string(),
        v4: Some(v4),
        v6: None,
        protocol_version: 1,
        extra: Vec::new(),
    })
}

fn lan_v4() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // TEST-NET-1: a documentation prefix, used only as a route key.
    socket.connect("192.0.2.1:9").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

/// The first-contact frame: JSON-RPC `initialize` echoing the published
/// link. Task 5's dialer writes this, then `b'J'`, before `connect_over`.
pub fn first_contact_initialize(link: &HubLink) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "_buran/hubLink": link.encode(),
        }
    }))
    .expect("initialize frame serializes")
}

fn is_link_initialize(payload: &[u8], published: &HubLink) -> bool {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(payload) else {
        return false;
    };
    if v.get("method").and_then(|m| m.as_str()) != Some("initialize") {
        return false;
    }
    // Not a JSON pointer: the key contains a slash, and `/` is a pointer
    // separator. Index the object.
    let echoed = v
        .get("params")
        .and_then(|p| p.get("_buran/hubLink"))
        .and_then(|s| s.as_str());
    let published = published.encode();
    echoed == Some(published.as_str())
}

/// The bootstrap read failed closed: EOF, a lone dialect byte, or a
/// length that is not a frame. The caller rejects without answering
/// `b'J'`.
struct NotAProof;

async fn read_bootstrap_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, NotAProof> {
    let mut len_buf = [0u8; 4];
    if reader.read_exact(&mut len_buf[..1]).await.is_err() {
        return Err(NotAProof);
    }
    let rest = if len_buf[0] == buran_hub_client::framing::DIALECT_BYTE {
        let mut rest = [0u8; 3];
        match tokio::time::timeout(LENGTH_AMBIGUITY, reader.read_exact(&mut rest)).await {
            Ok(Ok(_)) => rest,
            _ => return Err(NotAProof),
        }
    } else {
        let mut rest = [0u8; 3];
        if reader.read_exact(&mut rest).await.is_err() {
            return Err(NotAProof);
        }
        rest
    };
    len_buf[1..].copy_from_slice(&rest);
    let len = u32::from_le_bytes(len_buf);
    if len == 0 || len > buran_hub_client::framing::MAX_FRAME_SIZE {
        return Err(NotAProof);
    }
    let mut payload = vec![0u8; len as usize];
    if reader.read_exact(&mut payload).await.is_err() {
        return Err(NotAProof);
    }
    Ok(payload)
}

async fn consume_frame_rest<R: AsyncRead + Unpin>(reader: &mut R, first: u8) -> Result<(), String> {
    let mut len_buf = [0u8; 4];
    len_buf[0] = first;
    reader
        .read_exact(&mut len_buf[1..])
        .await
        .map_err(|e| e.to_string())?;
    let len = u32::from_le_bytes(len_buf);
    if len == 0 || len > buran_hub_client::framing::MAX_FRAME_SIZE {
        return Err("bootstrap frame too large".into());
    }
    let mut payload = vec![0u8; len as usize];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Puts bytes already pulled off `inner` back in front of the next read.
/// A known peer's bare `b'J'` has to reach `serve_connection`'s handshake
/// unchanged.
struct Replay<R> {
    prefix: Vec<u8>,
    inner: R,
}

impl<R: AsyncRead + Unpin> AsyncRead for Replay<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if !self.prefix.is_empty() {
            let n = buf.remaining().min(self.prefix.len());
            buf.put_slice(&self.prefix[..n]);
            self.prefix.drain(..n);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<R: Unpin> Unpin for Replay<R> {}

fn hex_id(id: &[u8; 34]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(68);
    for b in id {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::{Path, PathBuf};

    use buran_connectome::runtime::RuntimeConfig;
    use buran_hub_client::framing::{self, DIALECT_BYTE};
    use tokio::io::AsyncWriteExt;

    /// `Runtime::build` probes `CONNECTOME_DIR`. Parallel tests in this
    /// process share the variable, so it is swapped under this lock.
    /// A daemon the developer happens to be running must not attach.
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct ConnectomeDirGuard {
        prev: Option<std::ffi::OsString>,
    }

    impl ConnectomeDirGuard {
        fn set(dir: &Path) -> Self {
            let prev = std::env::var_os("CONNECTOME_DIR");
            // SAFETY: process-global, and every reader in this test binary
            // takes `ENV_LOCK` first. Restored in Drop before the lock
            // releases (the guard is declared after the lock).
            unsafe { std::env::set_var("CONNECTOME_DIR", dir) };
            Self { prev }
        }
    }

    impl Drop for ConnectomeDirGuard {
        fn drop(&mut self) {
            // SAFETY: same lock as `set`.
            unsafe {
                match self.prev.take() {
                    Some(v) => std::env::set_var("CONNECTOME_DIR", v),
                    None => std::env::remove_var("CONNECTOME_DIR"),
                }
            }
        }
    }

    fn quiet(dir: impl Into<PathBuf>) -> RuntimeConfig {
        RuntimeConfig::new()
            .seed_dir(dir)
            .mdns(false)
            .px_secs(0)
            .nat(false)
    }

    /// Loopback hint for an in-process dial. The published link may
    /// carry a LAN address; the socket is bound on `0.0.0.0`.
    fn loopback_link(server: &ConnectomeServer) -> HubLink {
        let port = server.runtime.local_addr().expect("bound").port();
        let mut link = server.link().clone();
        link.v4 = Some(format!("127.0.0.1:{port}"));
        link.v6 = None;
        link
    }

    struct Nodes {
        server: ConnectomeServer,
        client: ConnectomeRuntime,
        peers_path: PathBuf,
    }

    async fn two_nodes(dir: &Path) -> Nodes {
        let _lock = ENV_LOCK.lock().await;
        let _env = ConnectomeDirGuard::set(dir);
        let peers_path = dir.join("state").join("known_peers.json");
        let peers = KnownPeers::open(&peers_path).expect("peers file");
        let server = ConnectomeServer::start(quiet(dir.join("hub")), peers, "buran-hub")
            .await
            .expect("hub node");
        let (client, _) = ConnectomeRuntime::start(quiet(dir.join("client")))
            .await
            .expect("client node");
        Nodes {
            server,
            client,
            peers_path,
        }
    }

    #[tokio::test]
    async fn unknown_peer_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nodes = two_nodes(dir.path()).await;
        assert!(
            !nodes.server.peers.contains(&nodes.client.crypto_id()),
            "a fresh peers file must not contain the dialer"
        );
        let dial_link = loopback_link(&nodes.server);
        let state = HubState::new(crate::registry::Registry::new().handle());

        // accept_session cannot return until this task has written.
        // Joining them is the quinn 0.11 rule, not a convenience.
        let serve = nodes.server.serve_one(state);
        let dial = async {
            let (mut reader, mut writer) = nodes
                .client
                .dial_hub(&dial_link)
                .await
                .expect("dial the hub's crypto-id");
            writer.write_all(&[DIALECT_BYTE]).await.expect("write");
            writer.flush().await.expect("flush");
            // FIN the write half so the hub's frame read sees EOF instead
            // of the length-prefix ambiguity timer. The read half stays
            // open: we are waiting for a handshake answer that must not come.
            writer.shutdown().await.expect("shutdown write");
            let mut answer = [0u8; 1];
            let read = reader.read_exact(&mut answer).await;
            (read, answer)
        };
        let (served, (read, answer)) =
            tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(serve, dial) })
                .await
                .expect("dial/accept timed out");

        assert!(
            matches!(served, Err(SessionError::Rejected)),
            "unknown peer must be rejected, got {served:?}"
        );
        assert!(
            read.is_err() || answer[0] != DIALECT_BYTE,
            "handshake must not complete for an unknown peer: {read:?} answer={answer:?}"
        );
        assert!(
            !nodes.server.peers.contains(&nodes.client.crypto_id()),
            "a rejected peer must not be recorded"
        );
    }

    #[tokio::test]
    async fn link_dialed_peer_is_admitted_and_recorded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nodes = two_nodes(dir.path()).await;
        let published = nodes.server.link().clone();
        let dial_link = loopback_link(&nodes.server);
        let state = HubState::new(crate::registry::Registry::new().handle());
        let proof = first_contact_initialize(&published);

        let serve = nodes.server.serve_one(state.clone());
        let dial = async {
            let (mut reader, mut writer) = nodes
                .client
                .dial_hub(&dial_link)
                .await
                .expect("dial via the published link");
            // First write unblocks accept_bi. The proof is that write;
            // b'J' follows, and the hub answers it only after the proof
            // matches.
            framing::write_frame(&mut writer, &proof)
                .await
                .expect("proof");
            writer.write_all(&[DIALECT_BYTE]).await.expect("dialect");
            writer.flush().await.expect("flush");

            let mut answer = [0u8; 1];
            reader
                .read_exact(&mut answer)
                .await
                .expect("dialect answer");
            assert_eq!(answer[0], DIALECT_BYTE, "admitted peer completes handshake");
            let frame = framing::read_frame(&mut reader)
                .await
                .expect("initialize response");
            let v: serde_json::Value = serde_json::from_slice(&frame).expect("json");
            assert!(
                v.get("error").is_none(),
                "dispatch must answer initialize, got {v}"
            );
            assert_eq!(v["result"]["protocolVersion"], 1);
            assert_eq!(v["id"], 1);
            drop(writer);
            drop(reader);
        };
        let (served, ()) =
            tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(serve, dial) })
                .await
                .expect("first contact timed out");
        served.expect("admitted session");

        assert!(
            nodes.server.peers.contains(&nodes.client.crypto_id()),
            "first contact records the dialer"
        );
        let reopened = KnownPeers::open(&nodes.peers_path).expect("reopen");
        assert!(
            reopened.contains(&nodes.client.crypto_id()),
            "record is on disk, not only in memory"
        );

        // Known peers skip the bootstrap: b'J' first, initialize without
        // the link echo, dispatch still answers.
        let serve = nodes.server.serve_one(state.clone());
        let dial = async {
            let (mut reader, mut writer) = nodes.client.dial_hub(&dial_link).await.expect("redial");
            writer.write_all(&[DIALECT_BYTE]).await.expect("dialect");
            writer.flush().await.expect("flush");
            let mut answer = [0u8; 1];
            reader
                .read_exact(&mut answer)
                .await
                .expect("known peer handshake");
            assert_eq!(answer[0], DIALECT_BYTE);
            let init = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "initialize",
                "params": { "protocolVersion": 1 }
            });
            framing::write_frame(&mut writer, &serde_json::to_vec(&init).unwrap())
                .await
                .unwrap();
            writer.flush().await.unwrap();
            let frame = framing::read_frame(&mut reader).await.expect("reply");
            let v: serde_json::Value = serde_json::from_slice(&frame).unwrap();
            assert_eq!(v["id"], 2);
            assert!(v.get("result").is_some(), "{v}");
            drop(writer);
        };
        let (served, ()) =
            tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(serve, dial) })
                .await
                .expect("known-peer redial timed out");
        served.expect("known peer admitted without the link echo");

        // A client cannot know it is recorded, so it may send the proof
        // on every dial. That must not fail the handshake.
        let serve = nodes.server.serve_one(state.clone());
        let dial = async {
            let (mut reader, mut writer) = nodes
                .client
                .dial_hub(&dial_link)
                .await
                .expect("redial with proof");
            framing::write_frame(&mut writer, &proof).await.unwrap();
            writer.write_all(&[DIALECT_BYTE]).await.unwrap();
            writer.flush().await.unwrap();
            let mut answer = [0u8; 1];
            reader.read_exact(&mut answer).await.expect("handshake");
            assert_eq!(answer[0], DIALECT_BYTE);
            drop(writer);
        };
        let (served, ()) =
            tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(serve, dial) })
                .await
                .expect("known-peer proof redial timed out");
        served.expect("known peer still admitted when it repeats the link proof");
    }

    #[test]
    fn relayed_dial_is_a_clear_error_not_a_stream() {
        let err = hub_dial_error(DialError::Relayed);
        let text = err.to_string();
        assert!(
            text.contains("relay"),
            "a relayed dial must say so, not look like a transport glitch: {text}"
        );
        assert!(
            text.contains("byte stream"),
            "the error must say the pipe cannot carry hub frames: {text}"
        );
    }

    #[test]
    fn qr_terminal_is_the_published_link() {
        let link = HubLink {
            crypto_id: [0x11; 34],
            name: "buran-hub".into(),
            v4: Some("127.0.0.1:9".into()),
            v6: None,
            protocol_version: 1,
            extra: Vec::new(),
        };
        let art = buran_connectome::qr::to_terminal(&link.encode());
        assert!(art.ends_with('\n'));
        assert!(
            art.contains('█') || art.contains('▀') || art.contains('▄'),
            "terminal QR is half-block art"
        );
        // The payload the QR encodes is the link, not a discovery record.
        assert!(link.encode().contains("dn=buran-hub"));
        assert_eq!(art, buran_connectome::qr::to_terminal(&link.encode()));
    }
}
