# ADR 0021: Multi-platform buran app — Tauri shell, jco-first WASM runtime

- Status: accepted
- Date: 2026-12-21
- Deciders: buran owner (Alexander), via design rounds
- Scope: **cross-project** — buran (harness/hub), act (components + jco web
  runtime), connectome (mobile thin-client transport)
- References: ADR 0001 (agent loop shape), ADR 0005 (fs exclusively via external
  MCP/ACT), ADR 0015 (session hub — mode 3's "thin client" target), ADR 0016
  (connectome transport — QR/bootstrap/admission the mobile thin client inherits),
  ADR 0019 (hub as subagent service)

## Context

buran is a headless ACP agent harness in Rust (see ADR 0001). Extending it to
mobile (iOS, Android) and desktop GUI must preserve three usage modes:

1. **Local agent + local model** — on-device inference (Apple Foundation
   Models, Android equivalents), agent core in-process.
2. **Local agent + remote model** — OpenAI-compatible providers, or a remote
   agent over connectome using its models.
3. **Thin client → buran-hub** — agent logic lives on a host; the device is
   only UI + connectome transport (the QR/`k`-secret bootstrap and
   known-peer admission of ADR 0016 are inherited verbatim).

Constraints and prior facts:

- act components are always **WASI Preview 2 or 3** component-model modules.
  act is embedded in the app, giving native extensibility via MCP/WASM tools.
  This concerns the **app shell only** — the AGENTS.md prohibition on WASM
  plugins inside the `buran serve` harness binary stands unchanged; act on the
  app side is consumed through MCP, as everywhere else.
- A **web (jco) runtime already exists** in the act project: it recompiles a
  component to browser wasm+JS glue at load time inside the browser.
- iOS App Store forbids JIT: native wasmtime cannot generate executable code
  (no mmap PROT_EXEC without forbidden entitlements). Android has no such
  limit.
- Existing ADRs keep the agent core (loop, transcripts, compaction,
  permissions) platform-neutral Rust.

## Decision

### 1. Shell: Tauri 2, single web UI codebase

One web UI (session list, ACP event stream, markdown render, provider
settings) serves desktop and mobile. Platform specifics are handled by
adaptation (safe-area, navigation) and native plugins (keychain,
notifications), not by per-platform native UIs. Rejected: KMP (second
language/runtime, JNI bridge to Rust core, duplicated provider logic),
per-platform native UIs (3–4 codebases for a solo developer, minimal payoff
for a chat-over-ACP surface).

The app hosts the agent runtime in-process for modes 1–2; mode 3 runs the
same UI with the local engine disabled ("thin mode").

### 2. Runtime matrix — staged

**Stage 1: jco web-runtime on all platforms.**

```
┌ WebView ─────────────────────────────────────────┐
│ main thread:  agent UI (Tauri front)             │
│ Worker(s):    act web-runtime (jco glue,         │
│               in-browser recompilation, exec)    │
└──────┬───────────────────────────────────────────┘
       │ buran-runtime-protocol (postMessage → Tauri IPC)
       ▼
 native Rust host: fs/sockets/fs-heavy ops, act policy checks
```

One runtime path means one bug matrix and one debug story. The same bundle
opens in a plain browser as a dogfood/conformance mirror — components that
depend on jco/JS specifics fail there loudly, which keeps them portable.

Recompilation cost is mitigated by:

- caching the compiled artifact keyed by component hash (invalidation =
  hash change). The cache lives **on the native side** (read/written through
  Tauri IPC), not in WebView storage: WKWebView Cache-API eviction is
  unpredictable, and "heavy state in the native host" is this ADR's own
  rule;
- build-time jco compilation for bundled modules; in-browser recompilation
  only for dynamically installed components.

**Stage 2 (optional, metric-driven): native wasmtime on Android.** No reason
to pay double-virtualization cost where JIT is legal, but no code written
until profiling shows visible tool latency/battery cost — or visible cost of
in-browser recompilation on low-end Android WebViews, which Stage 2 also
eliminates. Formally a backend swap behind the same protocol; UI unchanged.

### 3. buran-runtime-protocol — the stable contract

Host ↔ component-runtime messages defined independent of transport:
coarse-grained, whole-message (JSON/CBOR) calls; no chatty per-chunk
callbacks across the wasm→JS→native boundary. Transports (in-window
postMessage, Tauri IPC, native bridge, future browser fetch/WS) are
platform details. Heavy operations (recursive listing, hashing, grep-class
work, rabin chunking) live as native host functions, not inside components.

### 4. fs and sockets bridging

`wasi:filesystem` / `wasi:sockets` are host functions, not runtime
properties: the JS host implements the same interfaces over Tauri IPC to the
native Rust host, which performs real I/O **after** act-policy checks. This
is consistent with ADR 0005 — buran-the-harness carries no filesystem code;
here too, fs is not in the harness but in host functions around the runtime.
Consequence: the browser-runtime path is *more* restricted than native
wasmtime preopens — components cannot bypass policy at all. Connectome on
the jco path is exposed as session-level message streams (opened by the
native host), not raw QUIC sockets.

WASI Preview 2's async component ABI maps to JS promises natively — the
bridge is async end to end, no Asyncify penalty.

### 5. WASI versioning

The component's WASI world version is part of its act manifest. The runtime
checks it against the backend matrix: jco backend = p2 only (jco trails
wasmtime on p3); native wasmtime = p2 (+p3 when toolchain supports). CI
compiles every act component through jco as a portability conformance test.

## Consequences

- One UI codebase, one runtime path at launch; Android native speed is a
  drop-in later if metrics demand it.
- iOS must be benchmarked on a real device early (WKWebView memory pressure
  with Worker + jco + long sessions is the main risk).
- Frequent small fs/socket calls pay IPC latency; bulk work must stay in
  host functions. Expect the heavy/light split to evolve.
- p3 components arrive desktop-first; mobile stays p2 until jco catches up —
  encoded in the manifest matrix, not in component code.
- Background agent sessions on iOS (mode 3 with app killed) are a push/
  notification problem for buran-hub, independent of this ADR.
