ADR 0016: connectome transport for buran-hub
**Status**: Accepted
**Date**: 2026-12-03
**References**: ADR 0015 (session hub), design spec `.superpowers/sdd/2026-12-02-buran-connectome/` (tasks 1–7)

## Context

`buran-hub serve --connectome` announces the hub as a `buran://hub?…` link (rendered as a QR on stderr) and accepts remote hub clients over the connectome overlay, so a phone, another machine, or the WebUI can attach to the same live sessions without an ssh tunnel. The layer rides on the sibling workspace `GamePad64/connectome` (QUIC sessions, crypto-id profiles, hybrid discovery). This ADR records the decisions the tasks settled empirically.

## Decisions

### 1. Transport: the hub dialect verbatim over QUIC streams
The `b'J'` handshake byte plus length-delimited JSON frames (`buran_hub_client::framing`) run byte-identical over a connectome QUIC stream. `buran_connectome::transport::BridgeStream` re-joins the opaque `(impl AsyncWrite, impl AsyncRead)` halves of `SessionHandle::open_stream()` into one bidirectional object (generic over `(W, R)` — the halves are `impl Trait`, so the generic is the only seam), and the hub's unix-socket dispatch table (`serve_connection`) handles the bridged stream unchanged. No second handshake, no second codec. Quinn 0.11 contract: the dialer must have its first frame in flight while `accept_bi`/`accept_session` is pending — a dialer that writes nothing deadlocks both ends.

### 2. Seed location: connectome's own default dir, NOT the shared "default" profile
`buran.seed` lives in connectome's default directory (`CONNECTOME_DIR` env or `~/.config/connectome`), never in a shared "default" profile. Measured (Task 3): `Profile::create` writes `{dir}/{name}.seed` with mode 0600. Sharing a profile directory with connectome's other apps would share the crypto identity across roles; the hub's identity is the hub's alone.

### 3. Admission: application-level bearer secret, never discovery
Connectome's `SubnetPolicy` gates discovery-cache inserts (STORE, PX, mDNS), not QUIC sessions — "they reached accept" is not proof they hold the link, because a discovery announce carries the same crypto-id a dailer needs. So admission is buran's:

- Hub start draws `k` (32 bytes, `/dev/urandom`); the QR link carries it as the app-owned extra key `k`. It never appears in a discovery announce: browsing mDNS is not enough to attach.
- First contact is a length-delimited `initialize` whose `params._buran/hubLink` echoes the scanned URL **verbatim** (secret included), sent before the `b'J'` byte. The hub compares constant-time; a mismatch closes the socket before any handshake answer.
- A successful first contact is recorded in `~/.local/state/buran/known_peers.json` (0600); known peers skip the bootstrap and speak `b'J'` first.
- The bootstrap read has a 5 s deadline and a small frame cap (a dialer who writes a length and withholds the body can neither pin the accept loop nor force a 16 MiB allocation). The accept loop spawns per session.
- `k` rotates at hub start: a link scanned from a previous hub run is dead.

Alternatives considered: connectome `SubnetPolicy` (wrong layer, see above); per-peer pre-shared keys (no enrollment story for a phone scanning a QR).

### 4. Mode::Auto hybrid: attach connectomed when answering, embed otherwise
`ConnectomeRuntime::start` probes `CONNECTOME_DIR` for a running `connectomed` daemon: it attaches when one answers and embeds a full node in-process otherwise. Tests must pin `CONNECTOME_DIR` to an empty directory or a developer's running daemon silently changes what runs.

### 5. Relayed dials are unsupported in v1
`DialError::Relayed` surfaces to the user as "hub unreachable". A relay splice is a dialer-side outcome; the accept loop never sees one. Direct dials (LAN/mDNS/hole-punched) only.

### 6. CI strategy: stub manifests + `--no-default-features` (a sibling checkout is impossible)
Two measured facts drove this, and both blocked the obvious options:

1. **A checkout step cannot work**: the sibling connectome repo is local-only (no GitHub remote, no crates.io publication), so CI has nothing to clone.
2. **Feature-gating alone cannot work**: cargo resolves path dependencies at manifest-load time and fails `cargo metadata` — and therefore every cargo command — when a path-dep directory is missing, *even when the dependency is `optional = true` and its feature is off* (reproduced: workspace with an optional path dep to a moved-out directory fails `cargo metadata` with the feature disabled).

Hence the combined mechanism, the only one that satisfies both:

- Every crate gates its connectome usage behind a `connectome` feature, `default = ["connectome"]` locally, off in CI (`--workspace --no-default-features`).
- The sibling path deps in `crates/buran-connectome` are `optional = true`, tied to that feature.
- `.github/scripts/connectome-stubs.sh` drops four minimal manifests (`connectome-{runtime,node,session,crypto}`, empty `src/lib.rs`, never compiled since the feature is off) at the path-dep location so manifest loading resolves.
- Every inter-crate path dep (`buran-hub-client` from hub/tui/webui, `buran-hub` from tui's dev-deps) sets `default-features = false`, otherwise feature unification turns `connectome` back on for the whole graph and defeats the flag.

**Path-dep location**: relative to `crates/buran-connectome` in the MAIN checkout — `../../../../connectome/connectome/crates/…` — because the PR must build from a fresh main checkout with the sibling at `../connectome`. (Git worktrees sit deeper; a developer running the worktree either has the real checkout's directory layout or the sibling one level up from `.claude` — the path is chosen for the main checkout, which is where CI and users live.)

Cost of the strategy: CI never compiles the connectome layer, so gate regressions surface only locally. The e2e connectome suite (loopback QUIC, `hclient-mock`-free, real nodes in-process) runs on every local `cargo test --workspace` and is the guard.

**Also measured, recorded as environmental**: `buran-agent`'s `http_integration` tests (`http_health_endpoint_answers`, `http_initialize_new_session_prompt_roundtrip`) fail under `cargo test --workspace` when the sibling checkout's `connectome-node` (rustls `aws-lc-rs`) unifies with hclient's rustls (`ring`) — rustls then cannot pick a process CryptoProvider. Identical failure at HEAD without this branch's changes; per-crate runs pass. Not a buran bug; revisit if the sibling publishes or pins its rustls backend.
