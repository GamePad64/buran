# buran-connectome Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Hubs advertise themselves as connectome links rendered as QR codes (terminal ANSI / WebUI SVG); remote TUI/WebUI clients attach by scanning the link, with announce enabled but first-contact allowed only via the link.

**Architecture:** A thin `buran-connectome` crate wraps the sibling connectome workspace (path deps): link URL codec, QR rendering, an `AsyncRead/AsyncWrite` bridge over `SessionHandle` streams so the existing `HubConnection`/framing and the hub dispatch run unchanged over QUIC, and a hybrid discovery runtime (attach `connectomed` if present, embed otherwise — `Mode::Auto`). The hub gains `--connectome` (announce + accept inbound sessions into the existing dispatch, gated by `known_peers` recorded at first link-contact); the connector's `--hub` accepts `buran://hub?…` URLs dialed by crypto-id.

**Tech Stack:** connectome-node / connectome-runtime / connectome-session (path deps), quinn (transitive), a minimal QR matrix generator (`qrcodegen` 4.x, pure Rust), existing buran crates unchanged in their public contracts except locator URL dispatch.

**Spec:** `docs/superpowers/specs/2026-12-02-buran-connectome-design.md`

## Global Constraints

- Rust 2024 edition, MSRV = latest stable; `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` after every task.
- Connectome is a **path dependency** on the sibling checkout (`../connectome/connectome` relative to buran root; resolve exact crate paths at implementation). Never publish-path it; document in Cargo.toml comment.
- First-contact rule is a security property: no code path may admit a peer or dial anything except (a) explicit link crypto-id, (b) known_peers. Discovery lookup alone never connects.
- The b'J' framing/handshake is byte-identical over unix socket and connectome bridge — no dialect fork.
- Logs to stderr only; never stdout under serve.
- Conventional commits; American English.
- Tests must not require external network/daemons: embed-mode unit tests use in-process nodes on loopback; cross-host relay scenarios are manual DoD, not CI.

## Review Focus

1. **First-contact bypass:** any path where a peer not in `known_peers` gets served (lookup-only admission would be a Critical). Pinned in Task 5 (`unknown_peer_is_rejected`).
2. **Bridge byte-identity:** framing over the bridge must pass the *same* framing vectors as unix (drift = subtle incompatibility). Pinned in Task 3 (`framing_vectors_pass_over_bridge`).
3. **Link parse strictness:** a hostile/typo link must fail closed at parse (bad hex, wrong length, unknown version). Pinned in Task 1 (`parse_rejects_bad_links`).
4. **Auto-mode fallback:** `connectomed` down must degrade to embed without user-visible failure. Pinned in Task 4 (`auto_mode_falls_back_to_embed`).
5. **Seed handling:** profile seed file created 0600, never logged, never printed to QR. Pinned in Task 4 (`seed_file_permissions_and_no_logging`).

---

### Task 1: `buran-connectome` crate skeleton — HubLink codec + QR

**Files:**
- Create: `crates/buran-connectome/Cargo.toml`, `src/lib.rs`, `src/link.rs`, `src/qr.rs`, `tests/link.rs`
- Modify: root `Cargo.toml` (member), `Cargo.lock` resolves path deps

**Interfaces:**
- Produces:
  - `buran_connectome::link::{HubLink, LinkError}` with `HubLink { crypto_id: [u8; 34], name: String, v4: Option<String>, v6: Option<String>, protocol_version: u8, extra: Vec<(String, String)> }`, `encode() -> String` (`buran://hub?i=<68-lowercase-hex>&dn=<percent-encoded>&v4=<ip:port>&v6=[ip]:port&v=1` — connectome-standard keys `i`, `v4`, `v6`, `dn`, `v`; unknown keys preserved in `extra`), `parse(&str) -> Result<HubLink, LinkError>` (strict on scheme + `i` + `v`: exact 34-byte decode, lowercase hex, `v == 1`; tolerant elsewhere; missing name → default empty). This is the magnet-style general connectome link convention: app scheme identifies the app, `i/v4/v6/dn/v` are shared keys, the rest is app-owned.
  - `buran_connectome::qr::{to_terminal(url: &str) -> String, to_svg(url: &str) -> String, to_png(url: &str) -> Vec<u8>}`.
- Consumes: nothing.

- [ ] **Step 1: Failing tests** — `tests/link.rs`: encode/parse round-trip (`name` with spaces/Cyrillic percent-encoding), `parse_rejects_bad_links` (bad hex char, 33/35-byte hex, uppercase hex rejected, `v=2` rejected, wrong scheme, no query), unknown-key tolerance (`&future=x` parses), name default. `src/qr.rs` unit tests: SVG contains the URL (escaped), terminal art non-empty and contains `▀`/`▄` half-block chars, PNG starts with the 8-byte PNG magic.
- [ ] **Step 2: Run** `cargo test -p buran-connectome` → FAIL (missing crate items).
- [ ] **Step 3: Implement** link.rs (pure std; percent-encoding minimal helper for name — encode non-unreserved bytes) and qr.rs on `qrcodegen = "4"` (SVG hand-serialized: `<svg><path d="…"/></svg>`; terminal half-blocks; PNG via `image = { default-features = false, features = ["png"] }` OR minimal uncolored PNG writer — pick the smaller, justify in code comment).
- [ ] **Step 4: Verify** `cargo test -p buran-connectome && cargo clippy -p buran-connectome --all-targets -- -D warnings && cargo fmt --check`.
- [ ] **Step 5: Commit** `feat(connectome): HubLink codec and QR rendering (terminal/svg/png)`

---

### Task 2: Transport bridge + generic RawSocket

**Files:**
- Create: `crates/buran-connectome/src/transport.rs`, `tests/transport.rs`
- Modify: `crates/buran-hub-client/src/transport.rs` (generify `RawSocket` halves from `UnixStream` to `S: AsyncRead+AsyncWrite` or split generics), `crates/buran-hub-client/src/lib.rs`

**Interfaces:**
- Produces:
  - `buran_connectome::transport::BridgeStream` — pairs a connectome `SessionHandle::open_stream()` writer+reader into one object implementing `AsyncRead + AsyncWrite + Unpin`.
  - `buran_hub_client::transport::HubConnection::connect_over(reader, writer) -> HubConnection<BridgeWriter>` — generic constructor used by both unix (existing path unchanged) and connectome.
  - `buran_hub_client::transport::RawSocket::from_io(reader, writer)` generic (hub accept path uses it).
- Consumes: Task 1 crate; `connectome_session::SessionHandle`.
- The unix path must be **behaviorally unchanged**: `connect_unix` keeps its signature; existing tests pass untouched.

- [ ] **Step 1: Failing test** — `tests/transport.rs`: `framing_vectors_pass_over_bridge` — take the framing round-trip vectors already used in buran-hub-client tests, run them over `BridgeStream` wrapped in `HubConnection::connect_over` at one end and a dispatch-shaped reader at the other (tokio duplex-backed fake), assert byte-identical frames + b'J' handshake.
- [ ] **Step 2: Implement** — BridgeStream (split `open_stream` halves into a struct holding writer+reader, implement `AsyncRead`/`AsyncWrite` by delegation, poll-ready semantics); generify RawSocket (UnixStream stays a type alias where used by attach.rs; fix attach.rs/serve paths mechanically).
- [ ] **Step 3: Verify** full client tests + `cargo test --workspace` (attach path touched).
- [ ] **Step 4: Commit** `feat(connectome): transport bridge over SessionHandle; generic RawSocket`

---

### Task 3: Runtime hybrid + dial client (`runtime.rs`)

**Files:**
- Create: `crates/buran-connectome/src/runtime.rs`, `tests/runtime.rs`

**Interfaces:**
- Produces:
  - `buran_connectome::runtime::{ConnectomeRuntime, RuntimeConfig}` — `ConnectomeRuntime::start(cfg) -> Result<(Self, Handle-ish), RuntimeError>`; internally `Runtime::build(RuntimeConfig{mode: Auto, …}, Arc<ProfileRuntime>)` (Auto = attach-when-daemon, embed otherwise — exactly our hybrid).
  - `pub async fn dial_hub(link: &HubLink) -> Result<(impl AsyncRead, impl AsyncWrite), DialError>` — resolve crypto-id via discovery cache (runtime Handle::lookup), then `ProfileRuntime::dial(&HashCite)`, `SessionHandle::open_stream()`; returns the stream pair.
  - `pub async fn accept_session(rt) -> Result<(peer_id, stream pair), AcceptError>` — wraps `spawn_accept_loop`/endpoint accept: inbound QUIC → `SessionHandle::accept_stream()` + peer `HashCite`.
  - `pub fn crypto_id(&self) -> [u8; 34]` — the local node's identity for HubLink construction.
- Consumes: connectome-runtime `Runtime::build` (Mode::Auto), `connectome_node` ProfileRuntime/Endpoint, Task 1-2.
- Seed/profile bootstrap: first run creates the connectome profile seed at connectome's own default profile dir (per README convention, 0600); the exact location is the ADR 0016 open question — resolve by measuring connectome's seed-loading API during implementation and record the decision.

- [ ] **Step 1: Failing tests** — `auto_mode_falls_back_to_embed` (no daemon on the IPC path → build reports/behaves as Embed — stub the attach probe if it isn't injectable, else use a temp IPC base), `seed_file_permissions_and_no_logging` (seed file created with mode 0600, contents never appear in stderr capture), dial/accept round-trip between **two in-process nodes** on loopback (both embed, no daemon): node A dials node B's crypto-id via dial_hub, frames cross, accept side yields peer id.
- [ ] **Step 2: Implement** runtime.rs; keep all connectome types behind the crate boundary.
- [ ] **Step 3: Verify** crate tests + workspace build.
- [ ] **Step 4: Commit** `feat(connectome): hybrid discovery runtime, dial/accept, identity`

---

### Task 4: Hub `--connectome` — announce, QR to stderr, dial server, known_peers gate

**Files:**
- Create: `crates/buran-hub/src/connectome_server.rs`, `crates/buran-hub/src/known_peers.rs`
- Modify: `crates/buran-hub/src/main.rs` (`--connectome` flag), `crates/buran-hub/src/server.rs` (dispatch callable over bridge transport), `README.md` (QR line)

**Interfaces:**
- Produces: CLI `buran-hub serve --connectome`; on start: ConnectomeRuntime (Task 3), publish announce (payload = HubLink), print QR terminal art to stderr, spawn accept loop; each accepted session → `known_peers::check(peer_id)` → existing dispatch loop over `RawSocket::from_io`. `known_peers.rs`: state file `<state dir>/buran/known_peers.json` (0600), `record(peer)`, `contains(peer)`.
- Consumes: Tasks 1-3; existing dispatch.

- [ ] **Step 1: Failing tests** — `unknown_peer_is_rejected` (in-process node dials hub node with a *different* identity not in known_peers → connection closed before handshake completes); `link_dialed_peer_is_admitted_and_recorded` (peer added via first-contact with the link → dispatch answers `initialize`); known_peers file unit tests (0600, persistence across reopen).
- [ ] **Step 2: Implement.** First-contact semantics per spec: the ONLY admission paths are (a) the client dialed using the link's crypto-id (i.e. the peer arrived over the connectome accept path *with the hub's published link in hand*) — in practice: any inbound connectome session whose peer id is unknown gets a one-shot bootstrap window: the session is accepted ONLY until the client sends a valid `initialize` carrying the hub's current link id (`_buran/hubLink` echoed), then recorded in known_peers; subsequently known peers skip bootstrap. (Simplify during implementation if connectome's SubnetPolicy gives a cleaner admission hook — prefer the cleanest mechanism; document the choice.)
- [ ] **Step 3: Verify** `cargo test -p buran-hub` + full workspace; manual smoke: `buran-hub serve --connectome` prints a scannable QR (decode with a phone or zbarimg — document in DoD, not CI).
- [ ] **Step 4: Commit** `feat(hub): --connectome — announce, QR, dial server, known_peers gate`

---

### Task 5: Client URL dispatch + QR surfaces

**Files:**
- Modify: `crates/buran-hub-client/src/locator.rs` (URL dispatch), `crates/buran-hub/src/server.rs` (`_buran/hubLink` extension), `crates/buran-tui/src/main.rs` + `ui.rs` (QR keybinding), `crates/buran-webui/src/http.rs` (`GET /api/qr`), `crates/buran-webui/frontend/src/...` (Connect dialog SVG), `crates/buran-webui/frontend/src/lib/api.ts` (fetch QR)

**Interfaces:**
- Produces:
  - Locator: `--hub buran://hub?…` → `dial_hub` → `HubConnection::connect_over`; provenance `HubProvenance::RemoteConnectomeHub { name: String }`. Socket paths behave exactly as before.
  - Hub: `_buran/hubLink` → `{link: "buran://…", name}` (hub's own link; error when `--connectome` off).
  - TUI: keybinding (e.g. `q`) on the session screen renders `qr::to_terminal(link)` overlay; fetched via `_buran/hubLink`.
  - WebUI: `GET /api/qr` (token-gated) returns `{svg}`; Connect dialog in the SPA shows it (frontend vitest for the api wrapper + component render test if cheap).
- Consumes: Tasks 1-4.

- [ ] **Step 1: Failing tests** — locator: URL value routes to connectome dial (in-process two-node fixture from Task 3) and returns `RemoteConnectomeHub` provenance; `_buran/hubLink` returns the encoded link when on, errors when off; webui `/api/qr` gated by token like other /api (Rust test), api.ts wrapper unit test (vitest) decodes svg.
- [ ] **Step 2: Implement** all surfaces; QR fetch in TUI goes over the existing connection (no local link reconstruction).
- [ ] **Step 3: Verify** workspace tests + vitest + build; manual DoD note.
- [ ] **Step 4: Commit** `feat(connectome): client URL dispatch, _buran/hubLink, QR in TUI and webui`

---

### Task 6: ADR 0016 + README + docs + CI note

**Files:**
- Create: `docs/adr/0016-connectome-transport.md`
- Modify: `README.md` (remote hub section: QR workflow, Zed note — Zed CANNOT dial connectome; attach stays local-socket/ssh), `.github/workflows/ci.yml` (connectome path deps: ensure checkout of the sibling repo or vendor — decide + document; if the sibling isn't available in CI, gate connectome tests behind a feature `connectome` default-off in CI only, documented)

**Interfaces:** docs-only + CI wiring decision (record as part of ADR 0016: CI strategy for path deps on a sibling workspace).

- [ ] **Step 1: ADR 0016** — decisions: transport (b'J' over QUIC streams), admission model (link bootstrap + known_peers; SubnetPolicy alternative considered), seed location ruling (from Task 3 measurement), CI strategy for the sibling path dep (checkout action / feature gate), Mode::Auto hybrid.
- [ ] **Step 2: README** — remote hub section, QR workflow diagram, limitations (Zed over ssh tunnel only).
- [ ] **Step 3: CI** — whichever strategy ADR records; connectome tests green locally always.
- [ ] **Step 4: Verify** docs links resolve; commit `docs: ADR 0016, README remote-hub section, CI strategy for connectome`

---

### Task 7: Manual DoD scenario doc + final verification

**Files:**
- Modify: `README.md` (manual scenario: two machines/netns — scan QR → attach → prompt → permission approve/deny)

- [ ] **Step 1:** Write the manual scenario steps (commands on both hosts, expected observations at each step).
- [ ] **Step 2:** Full gates: `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings && cargo fmt --check`; vitest + build; e2e 5×.
- [ ] **Step 3:** Commit `docs: manual cross-host DoD scenario for connectome hubs`

## Final verification

```bash
cargo build --release --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
cd crates/buran-webui/frontend && npx vitest run && npm run build
# Manual DoD (not CI): QR on hub stderr decodes; remote client attaches by link;
# announce re-find after hub restart (same seed); unknown peer rejected.
```
