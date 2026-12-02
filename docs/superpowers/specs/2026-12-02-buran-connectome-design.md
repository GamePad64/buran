# buran ↔ connectome — remote hubs: design

- Status: draft (awaiting owner review)
- Date: 2026-12-02
- References: buran-hub spec (2026-12-01, ADR 0015), connectome v1 design
  (`../connectome/connectome/docs/superpowers/specs/2026-10-15-connectome-v1-design.md`)

## Problem

The hub is local-only today: clients reach it over a unix socket, remote
access means an ssh tunnel. The owner wants the hub to advertise itself as a
connectome link — rendered as a QR code — so that a remote client (TUI or
WebUI on another machine) can attach by scanning it. Connectome provides
P2P identity (post-quantum crypto-IDs), QUIC dial (direct, hole-punch, or
one-hop relay), and discovery (mDNS/PX/DHT). Agreed semantics:

- **Announce: yes.** The hub publishes itself into discovery so that a
  client that already knows the hub can re-find it as addresses change.
- **First contact: link-only.** Discovery lookup alone never grants a
  connection; the very first contact happens only by dialing the crypto-ID
  carried in the QR link. The hub records accepted first-contacts as peers.
- **Remote hub = a second source.** One active hub per client at a time
  (the locator's existing contract); multi-hub aggregation is v2.

## New crate: `buran-connectome`

Thin integration wrapper — the only crate in buran that depends on
connectome. Path dependency on the owner's local connectome workspace
(the same pattern as hclient), e.g.
`connectome-node = { path = "../../../connectome/connectome/crates/connectome-node" }`
— exact paths resolved at implementation time against the sibling checkout.

### `link.rs` — magnet-style link format

The link format is a **general, optional convention for connectome links**,
magnet-like: the URI scheme identifies the application, query keys carry a
standard connectome part plus free-form application parameters. Unknown
keys are tolerated; parsers fail closed only on the connectome-critical
keys.

Standard connectome keys (the shared convention):

| Key | Meaning |
|---|---|
| `i` | crypto-id, 68 lowercase hex (34 bytes) — the capability |
| `v4` | optional direct hint `ipv4:port` for fast dial |
| `v6` | optional direct hint `[ipv6]:port` |
| `dn` | display name (percent-encoded) |
| `v` | link format version (`1`) |

Application keys are free-form under the app's scheme; for buran:
`buran://hub?i=…&dn=…&v4=…&v6=…&v=1` (future buran keys appended without
breaking other apps' parsers, since each app reads its own scheme and
ignores unknown keys).

```rust
pub struct HubLink { pub crypto_id: [u8; 34], pub name: String,
                     pub v4: Option<String>, pub v6: Option<String>,
                     pub protocol_version: u8,
                     pub extra: Vec<(String, String)> }   // unknown keys preserved
impl HubLink {
    pub fn encode(&self) -> String;
    pub fn parse(s: &str) -> Result<HubLink, LinkError>;  // scheme must be buran://hub;
                                                          // i/v strict, rest tolerant
}
```

The URL is self-sufficient: dial prefers `v4`/`v6` direct hints (instant
QUIC), falls back to the standard relayed dial by crypto-id; the hub's
b'J' framing runs on top of the established QUIC session.

### `qr.rs`

Renders a `HubLink` URL to three representations, one crate dep for QR
matrix generation (`qrcodegen`-class, tiny, no image codecs):
- `to_terminal(url) -> String` — ANSI half-block art for stderr/TUI;
- `to_svg(url) -> String` — for the WebUI (`GET /api/qr`);
- `to_png(url) -> Vec<u8>` — buffer for copy/share flows.

### `transport.rs`

Bridge `AsyncRead + AsyncWrite` adapter over a connectome dial handle so
the **existing** `buran_hub_client` framing and `HubConnection` run
unchanged over QUIC: `HubConnection::connect_over(reader, writer)` (or
generics on the existing constructor if it is already transport-generic —
implementation checks; the hub server side accepts any
`AsyncReadWrite` pair in its dispatch loop the same way). The b'J'
handshake and frame semantics are byte-identical on both transports.

### `runtime.rs`

Owns the connectome discovery runtime in hybrid mode:
- **attach** if a `connectomed` answers the discovery probe (Runtime::build
  handles this);
- **embed** otherwise: in-process mDNS/PX/DHT backends.
Publishes the hub's announce record — payload carries the HubLink
(crypto-id, name, version) — with the runtime's standard ttl/2.1 re-sign.
Lookup is exposed for clients' re-dial of **known** hubs only.

## Hub side (`buran-hub serve --connectome`)

- Generates/loads a connectome profile seed (per-profile seed file, 0600,
  first run creates it — connectome's own convention).
- Publishes the announce; prints the QR (terminal art) to **stderr** at
  startup alongside the existing socket line.
- **Dial server**: accepts inbound QUIC sessions (connectome-node accept
  path) and hands each to the same dispatch loop as the unix socket
  (identical b'J' handshake, identical method table — the transport is the
  only difference).
- **known_peers**: accepted first-contacts recorded in the hub state dir.
  An inbound session from a crypto-id not in `known_peers` is closed
  immediately (stderr log). Discovery lookup never admits a peer by itself.
- Offline/degraded connectome (no network, seed missing) → feature is
  simply off: no QR, no announce, unix socket unaffected.

## Client side (`buran-hub-client`)

- `--hub` / `BURAN_HUB_SOCKET` gain a second value shape: a `buran://hub?…`
  URL. Schema dispatch: path/socket value → unix connect (today's path);
  `buran://` → connectome dial by crypto-id → transport bridge → the same
  `HubConnection`.
- Hub provenance gains `RemoteConnectomeHub` (name shown in UI badges);
  the locator resolves the URL's crypto-id first from the runtime's
  discovery cache, falling back to a plain dial with the runtime's own
  relay path.
- TUI: `--hub buran://…` works; a keybinding/command renders the *current
  hub's* QR as terminal art (requested from the hub over the wire:
  `_buran/hubLink` extension returning the hub's own HubLink — clients
  never reconstruct it from local state).
- WebUI: `--hub buran://…` works; `GET /api/qr` (token-gated like other
  /api routes) returns the SVG; the Connect dialog shows it as an image.

## Data flow

```
Hub host                                    Remote client
buran-hub serve --connectome                buran-tui --hub buran://hub?i=…
  ├─ runtime (embed|attach) ── announce ──▶ discovery (mDNS/PX/DHT)
  ├─ QR to stderr (terminal art)            ├─ scan QR
  └─ accept QUIC sessions ─┐                ├─ dial crypto-id (direct|punch|relay)
                           ▼                ▼
                    b'J' framing over QUIC ─ same dispatch as unix socket
```

## Error handling

| Case | Behavior |
|---|---|
| Dial fails (offline, no relay) | Client: "hub unreachable" error; user retries. |
| Peer not in known_peers dials | Hub closes the session immediately; stderr log. |
| Hub identity changed (new seed) | Old links invalid; client surfaces "hub identity changed" on mismatch. |
| connectomed not running | Runtime falls back to embed (no user action). |
| Connectome unavailable entirely | Feature off; unix-socket flow unchanged; no QR printed. |
| Malformed link (bad hex/version) | `LinkError` at parse time, before any dial. |

## Testing

- `link.rs`: encode/parse round-trip, hex validation, version gate, unknown-key tolerance.
- `qr.rs`: SVG contains the URL; terminal art is non-empty and printable; PNG header sanity.
- `transport.rs`: duplex frame tests (existing framing vectors) + hub dispatch over the bridge with an in-memory bridge pair.
- `runtime.rs`: attach-vs-embed selection logic (probe stubbed); publish payload encodes HubLink (against a stubbed runtime handle).
- Hub: known_peers gate — anonymous inbound rejected, link-dialed peer accepted; dispatch-over-bridge integration reusing the existing server test suite against the bridge transport.
- Client: locator URL dispatch (URL → connectome path, path → unix path), provenance badge.
- Cross-host/relay e2e stays a **manual DoD scenario** (documented in README): two machines (or netns), scan → attach → prompt → permission.

## Out of scope (v1)

- Multi-hub aggregation in one client UI (v2).
- Automated relay/NAT e2e in CI (manual scenario).
- Encrypted announce payloads (name + crypto-id are public by design; the id is the capability).
- WebUI real-time QR regeneration (static per hub identity).

## Open question (record in ADR 0016 during implementation)

Where the connectome profile seed lives for the hub (`~/.config/buran/connectome/`
vs connectome's own default profile dir) — decide with a measurement of
connectome's seed-loading API at implementation time.
