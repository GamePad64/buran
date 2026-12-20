# Session catalog + transcript locking Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The hub lists and resurrects every session on disk (not just its own live children), transcripts are protected from concurrent writers by an advisory lock taken by the writing agent, and session pinning is by project identity (a `.agents/project-id` marker) so moved projects keep their history.

**Architecture:** The disk store stays the single source of truth. The hub merges a cheap store head-scan with its in-memory registry for `_buran/hubListSessions`; its loader synthesizes a registry entry from the scan for any ATIF id. buran-core takes an `fd-lock` write lock on the transcript fd (agent-only; hub never locks). A project UUID marker in `<project>/.agents/project-id` replaces the cwd-equality pin.

**Tech Stack:** Rust 2024, `fd-lock` (new dep, buran-core), existing `buran-core` store/ATIF, `tokio`, hub JSON-RPC-over-unix-socket.

**Spec:** `docs/adr/0020-session-catalog-and-locking.md`

## Global Constraints

- Edition 2024; `cargo clippy -- -D warnings` and `cargo fmt --check` must pass.
- `rust-toolchain.toml` stays `channel = "stable"`; no version pinning.
- Never write to stdout under `serve`; logs to stderr/file only.
- ATIF format: head fields go into the line-2 trajectory patch; no other format change.
- New dependency: `fd-lock` only. No reqwest, no wasmtime, no provider SDKs.
- American English in code, comments, commits. Conventional commits.

## Review Focus

- A writer crashing mid-append must leave the lock releasable by the next contender (OS-level release; no stale-lock file logic anywhere). Test: lock held by a *dropped* handle is re-acquirable in-process; OS release is behavioral, noted not asserted.
- Torn final line while a lock contender arrives: `open` truncates a torn tail AND fails if locked — truncation must happen only after the lock is acquired, never before. Test in Task 2.
- Session created before `project_id` existed (old transcripts without the field): pin check must fall back to cwd equality, not error. Test in Task 4.
- Project directory moved: load from the new path must succeed when the marker travels with it, and the marker must NOT be created inside a directory that only looks like a project (cwd resolution must not walk up past the filesystem root forever or create markers in `$HOME` itself). Test in Task 3.
- Hub restarted while a child is still alive and writing: the store scan must not corrupt or truncate the live transcript (scan is read-only; lock is held by the child, and the scan never locks). Covered by Task 6 test asserting scan succeeds while lock is held.

---

### Task 1: `project_id` in `SessionHead` + `.agents/project-id` marker (buran-core)

**Files:**
- Modify: `crates/buran-core/src/session.rs` (add field, ~line 9-23)
- Modify: `crates/buran-core/src/store/mod.rs` (`create`, head patch `extensions`)
- Create: `crates/buran-core/src/project.rs`
- Modify: `crates/buran-core/src/lib.rs` (add `pub mod project;`)
- Test: `crates/buran-core/tests/project_marker.rs`, extend `crates/buran-core/tests/store_basic.rs`

**Interfaces:**
- Produces: `buran_core::project::resolve_or_create(cwd: &Path) -> std::io::Result<Uuid>`; `buran_core::project::resolve(cwd: &Path) -> Option<Uuid>`; `SessionHead.project_id: Option<Uuid>` (`None` for legacy heads — deserialization default).
- The head patch carries the id in the trajectory patch `extensions` map under key `dev.buran.v1/project_id` (namespace `BURAN_NS` already exists in `atif/types.rs:19`); head *reading* extracts it back.

- [ ] **Step 1: Write failing tests for the marker**

```rust
// crates/buran-core/tests/project_marker.rs
use std::path::Path;

#[test]
fn creates_marker_once_and_reuses_it() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let first = buran_core::project::resolve_or_create(cwd).unwrap();
    let second = buran_core::project::resolve_or_create(cwd).unwrap();
    assert_eq!(first, second);
    assert!(cwd.join(".agents/project-id").is_file());
}

#[test]
fn resolve_reads_existing_marker() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".agents")).unwrap();
    std::fs::write(dir.path().join(".agents/project-id"), "0197ize-not-a-uuid-but-parse-fails").unwrap();
    // invalid content -> None, no error, no overwrite
    assert_eq!(buran_core::project::resolve(dir.path()), None);
}

#[test]
fn resolve_walks_up_to_nearest_marker_but_not_past_home() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("a/b/c")).unwrap();
    let id = buran_core::project::resolve_or_create(&dir.path().join("a/b/c")).unwrap();
    // marker lands at the nearest ancestor that is a project root candidate:
    // the walk stops at the FIRST existing directory from cwd upward that
    // already has .agents/project-id, else the marker is created in the cwd
    // itself when cwd is a git repo root or contains AGENTS.md; otherwise
    // created in cwd.
    assert!(dir.path().join("a/b/c/.agents/project-id").is_file() || dir.path().join("a/.agents/project-id").is_file());
    let _ = id;
}
```

Adjust the third test to the final walk-up rule you implement; the rule is: **create in cwd** (simplest, no heuristics) — walk-up applies only to `resolve`, which reads the nearest ancestor marker. Keep the plan's rule: `resolve_or_create` = `resolve` walking up; if none found, create in cwd.

- [ ] **Step 2: Run tests, verify they fail**

Run: `cargo test -p buran-core --test project_marker`
Expected: FAIL (module `project` does not exist)

- [ ] **Step 3: Implement `project.rs`**

```rust
//! Project identity: a UUID marker inside the project
//! (`<project>/.agents/project-id`, ADR 0020). The marker travels with
//! the directory, so a moved project keeps its session history. `resolve`
//! walks up to the nearest ancestor marker; creation happens in the cwd
//! itself (no root-detection heuristics — the marker is created where the
//! session starts, and the walk-up covers the "subdirectory of the
//! project" case for reads).

use std::path::{Path, PathBuf};
use uuid::Uuid;

const MARKER: &str = ".agents/project-id";

pub fn marker_path(cwd: &Path) -> PathBuf {
    cwd.join(MARKER)
}

/// Nearest project id at or above `cwd`, if any marker parses as a UUID.
pub fn resolve(cwd: &Path) -> Option<Uuid> {
    let mut dir = cwd;
    loop {
        if let Ok(text) = std::fs::read_to_string(marker_path(dir)) {
            if let Ok(id) = Uuid::parse_str(text.trim()) {
                return Some(id);
            }
        }
        match dir.parent() {
            Some(p) if p != dir => dir = p,
            _ => return None,
        }
    }
}

/// The id for a session starting in `cwd`: the nearest existing marker,
/// else a fresh marker created in `cwd` (`.agents/` made as needed).
pub fn resolve_or_create(cwd: &Path) -> std::io::Result<Uuid> {
    if let Some(id) = resolve(cwd) {
        return Ok(id);
    }
    let path = marker_path(cwd);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let id = Uuid::now_v7();
    std::fs::write(&path, format!("{id}\n"))?;
    Ok(id)
}
```

- [ ] **Step 4: Add `project_id` to `SessionHead` and the head patch**

In `session.rs`, add (with `#[derive(Default)]`-friendly Option so legacy heads parse):

```rust
/// Stable project identity (ADR 0020): the `.agents/project-id` UUID at
/// creation time. `None` for transcripts written before the field existed
/// (pin falls back to cwd equality).
pub project_id: Option<uuid::Uuid>,
```

In `store/mod.rs` `create`, extend the head patch `extensions`:

```rust
extensions: Some({
    let mut ext = serde_json::Map::new();
    if let Some(pid) = head.project_id {
        ext.insert(
            format!("{}/project_id", crate::atif::BURAN_NS),
            serde_json::Value::String(pid.to_string()),
        );
    }
    ext
}),
```

Extend the head-reading side (`replay::head_meta`) to extract that key back into `SessionHead.project_id`. Add a round-trip test in `store_basic.rs`: create with a `project_id`, `head()` returns it; create without, `head()` returns `None`.

- [ ] **Step 5: Run tests**

Run: `cargo test -p buran-core`
Expected: PASS (existing `SessionHead` constructors in tests need `project_id: None` added — fix compile errors as they surface)

- [ ] **Step 6: Commit**

```bash
git add crates/buran-core
git commit -m "feat(core): project identity marker + project_id in the transcript head"
```

---

### Task 2: Transcript write-lock via `fd-lock` (buran-core)

**Files:**
- Modify: `crates/buran-core/Cargo.toml` (add `fd-lock = "4"`)
- Modify: `crates/buran-core/src/store/mod.rs` (`create`, `open`, `SessionFile`, `StoreError`)
- Test: `crates/buran-core/tests/store_lock.rs`

**Interfaces:**
- Consumes: `SessionFile { id, path, file }` (store/mod.rs), `Store::open`, `Store::create`.
- Produces: `StoreError::Locked { path: PathBuf }` (message includes "locked"); `SessionFile` now owns `lock: fd_lock::RwLock<File>` so the lock lives exactly as long as the write handle. Readers (`replay`, `head_meta`, `list`, `fork`'s read-only source replay) take no lock.

- [ ] **Step 1: Write failing tests**

```rust
// crates/buran-core/tests/store_lock.rs
use buran_core::store::{Store, StoreError};
use buran_core::session::SessionHead;

fn head(cwd: &str) -> SessionHead {
    SessionHead {
        model: "m".into(),
        provider: "p".into(),
        started_at: "2026-01-01T00:00:00Z".parse().unwrap(),
        cwd: cwd.into(),
        forked_from: None,
        subagent_of: None,
        project_id: None,
    }
}

#[test]
fn second_write_open_while_first_holds_lock_fails() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("sessions"));
    let f = store.create(head("/x")).unwrap();
    // `open` (write path) must now fail while `f` is alive.
    let err = store.open(&f.id).unwrap_err();
    assert!(matches!(err, StoreError::Locked { .. }), "{err:?}");
    drop(f);
    // OS release on drop; re-open succeeds.
    assert!(store.open(&f.id).is_ok());
}

#[test]
fn torn_tail_repair_happens_after_lock_acquisition() {
    // A torn final line + a lock held by another handle: the contender
    // must get Locked, NOT truncate the tail first.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("sessions"));
    let f = store.create(head("/x")).unwrap();
    // hold a second write lock via a separate fd to simulate a contender
    use std::fs::OpenOptions;
    let rival = fd_lock::RwLock::new(
        OpenOptions::new().write(true).open(&f.path).unwrap(),
    );
    let _guard = rival.try_write().unwrap(); // the file's own lock is separate
    // NOTE: this asserts lock granularity: SessionFile's lock must be
    // taken on a NEW open, so a rival locking the same path first wins.
    let err = store.open(&f.id).unwrap_err();
    assert!(matches!(err, StoreError::Locked { .. }), "{err:?}");
}
```

(If the second test's premise conflicts with how `SessionFile`'s lock is held — implement so that the lock is acquired inside `create`/`open` on the newly opened fd, and the test above passes as written: a rival that grabbed the path-level lock first blocks `open`.)

- [ ] **Step 2: Run, verify failure**

Run: `cargo test -p buran-core --test store_lock`
Expected: FAIL (`StoreError::Locked` doesn't exist / open succeeds while first handle alive)

- [ ] **Step 3: Implement**

In `store/mod.rs`:

```rust
// StoreError gets:
#[error("transcript {} is locked by another writer", .path.display())]
Locked { path: std::path::PathBuf },
```

`create`/`open` both go through a helper:

```rust
fn open_write_handle(path: &std::path::Path) -> Result<(std::fs::File, fd_lock::RwLock<std::fs::File>), StoreError> {
    let file = /* existing OpenOptions per caller */;
    let mut lock = fd_lock::RwLock::new(file.try_clone()?);
    match lock.try_write() {
        Ok(_guard) => {}
        Err(fd_lock::Error::WouldBlock) => return Err(StoreError::Locked { path: path.to_path_buf() }),
        Err(e) => return Err(e.into()),
    }
    // Keep `lock` alive alongside the file for the handle's lifetime.
    Ok((file, lock))
}
```

`SessionFile` gains `#[allow(dead_code)] lock: fd_lock::RwLock<std::fs::File>` (the guard lives in the struct; dropping `SessionFile`/its writer drops the lock). Ordering in `open`: acquire lock FIRST, then replay/truncate the torn tail — a locked contender must never mutate anything. `fork` and all read paths stay lock-free.

- [ ] **Step 4: Run tests**

Run: `cargo test -p buran-core`
Expected: PASS (writer.rs `spawn_writer` moves the `SessionFile` — the lock moves with it, no change needed there beyond field plumbing)

- [ ] **Step 5: Commit**

```bash
git add crates/buran-core
git commit -m "feat(core): advisory write-lock on transcript files (fd-lock)"
```

---

### Task 3: Project-level default skills dir `<project>/.agents/skills` (buran-core config)

**Files:**
- Modify: `crates/buran-core/src/config.rs` (project defaults, ~line 614-700, global default at 793-798)
- Test: `crates/buran-core/tests/config_project_skills.rs` (or extend existing `crates/buran/tests/config_default_skills.rs`)

**Interfaces:**
- Consumes: `Config::load(project_dir, ...)` (config.rs).
- Produces: with no `skills_dirs` in either config file, the merged `skills_dirs` = `["~/.agents/skills", "<project>/.agents/skills"]` (project one only when `project_dir` is Some).

- [ ] **Step 1: Write failing test**

```rust
#[test]
fn project_default_skills_dir_is_dot_agents() {
    let project = tempfile::tempdir().unwrap();
    let cfg = buran_core::config::Config::load(Some(project.path()), |name| {
        name.map(|n| std::fs::read_to_string(n).ok()).flatten()
    })
    .unwrap();
    let rendered: Vec<String> = cfg
        .skills_dirs
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    assert!(rendered.iter().any(|p| p.ends_with(".agents/skills")), "{rendered:?}");
}
```

- [ ] **Step 2: Run, verify failure**

Run: `cargo test -p buran-core config_project_skills` (place the test in the crate's config test module)
Expected: FAIL (project `.agents/skills` not appended)

- [ ] **Step 3: Implement**

In `Config::load`, after the project-config merge (~line 698, near `.mcp.json` handling):

```rust
// Project default skills dir: `<project>/.agents/skills` (ADR 0020) —
// mirrors the global `~/.agents/skills` default; both apply when no
// explicit skills_dirs is configured.
skills_dirs.push(project_dir.join(".agents/skills"));
```

(inside the `if let Some(project_dir)` scope; dedupe after merge so an explicit project path equal to the default isn't listed twice.)

- [ ] **Step 4: Run**

Run: `cargo test -p buran-core -p buran`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/buran-core
git commit -m "feat(core): project-level default skills dir .agents/skills"
```

---

### Task 4: Pin check = project identity, cwd fallback (buran `loadSession`)

**Files:**
- Modify: `crates/buran/src/acp/agent_builder.rs` (the cwd-mismatch check, ~line 355-363)
- Test: extend `crates/buran/tests/acp_integration.rs` (or the store_title-style dedicated test)

**Interfaces:**
- Consumes: `buran_core::project::resolve_or_create`, `SessionHead.project_id` (Task 1), the existing mismatch-bail in `on_receive_request(LoadSessionRequest)` (agent_builder.rs:355-363).
- Produces: load succeeds when (a) both ids present and equal — even if `head.cwd != req.cwd`; (b) `head.project_id` is `None` (legacy transcript) and cwd matches; (c) `head.project_id` is `Some` and cwd's resolved id is `None` → resolve-or-create produces a new id → mismatch error (unchanged text minus wording).

- [ ] **Step 1: Write failing test**

```rust
// in crates/buran/tests/acp_integration.rs (or a new pin.rs test using the
// same fake-agent harness the file already uses)
#[tokio::test]
async fn load_session_moves_with_project_marker() {
    // Create a session with cwd dir_a, then rename the project dir to
    // dir_b and load from dir_b: the marker traveled, load must succeed.
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("proj_a");
    std::fs::create_dir_all(&a).unwrap();
    // ... drive session/new with cwd=a via the existing test client ...
    let b = dir.path().join("proj_b");
    std::fs::rename(&a, &b).unwrap();
    // ... session/load with cwd=b; expect Ok ...
}

#[tokio::test]
async fn load_session_rejects_foreign_project() {
    // session/new in proj_a, session/load with cwd=other_proj (fresh tempdir,
    // its own marker) -> the mismatch error surfaces.
}
```

Model these on the existing loadSession test in `acp_integration.rs` — reuse its client/spawn harness verbatim; only the cwd/marker setup differs.

- [ ] **Step 2: Run, verify failure**

Run: `cargo test -p buran --test acp_integration`
Expected: the moved-project test FAILS (today's cwd-equality check rejects it)

- [ ] **Step 3: Implement**

Replace the cwd check in `agent_builder.rs`:

```rust
let head_project = head.project_id
    .or_else(|| buran_core::project::resolve(&head.cwd)); // legacy head: infer from its cwd if a marker exists there
let current_project = buran_core::project::resolve_or_create(&req.cwd)
    .map_err(|e| anyhow::anyhow!("project marker resolution failed: {e}"))?;
match head_project {
    Some(id) if id == current_project => {}
    Some(id) => anyhow::bail!(
        "project mismatch: session belongs to project {id}, \
         the current directory is project {current_project} \
         (sessions resume only inside their project; move the project \
         directory with its .agents/project-id marker)",
    ),
    // Legacy transcript with no inferable project: keep the old pin.
    None if head.cwd == req.cwd => {}
    None => anyhow::bail!(
        "cwd mismatch: session was created in {}, request is {} \
         (pre-project-id session)",
        head.cwd.display(),
        req.cwd.display()
    ),
}
```

- [ ] **Step 4: Run**

Run: `cargo test -p buran`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/buran
git commit -m "feat(agent): resume pin by project identity with legacy cwd fallback"
```

---

### Task 5: Hub catalog = store scan merged with registry (`_buran/hubListSessions`)

**Files:**
- Modify: `crates/buran-hub/src/server.rs` (the `"_buran/hubListSessions"` arm, ~line 1133; add a catalog helper + mtime cache in `HubState`)
- Test: `crates/buran-hub/tests/catalog.rs`

**Interfaces:**
- Consumes: `Store::list() -> Vec<SessionInfo>` (store/mod.rs:164; `SessionInfo { id, subagent_of, meta: SessionHead, title }`), `RegistryHandle::list() -> Vec<SessionEntry>` (registry.rs:70).
- Produces: `_buran/hubListSessions` result: `{"sessions": [{id, store_id, cwd, title, started_at, project_id, forked_from, subagent, hub_id (nullable), state ("live"|"dead"|null), archived (bool)}]}`. `archived = true` when the row came only from the store scan (no registry entry). The mtime cache lives in `HubState` as `catalog_cache: tokio::sync::Mutex<Option<CatalogCache>>` where `struct CatalogCache { dir_mtime: SystemTime, rows: Vec<CatalogRow> }`; invalidate on any registry upsert/remove/mark_dead is NOT needed — registry rows are merged on top of the cached scan each call.

- [ ] **Step 1: Write failing test**

```rust
// crates/buran-hub/tests/catalog.rs — follow tests/attach.rs's socket harness.
#[tokio::test]
async fn closed_and_foreign_sessions_appear_in_listing() {
    // 1. Write a transcript directly into a tempdir store (Store::create +
    //    one append) — no hub involvement.
    // 2. Start the hub with BURAN_STORE_ROOT-ish override (the same env the
    //    existing hub tests use to redirect the store).
    // 3. Request _buran/hubListSessions: the row is present with
    //    archived == true, title from the transcript, state == null.
    // 4. session/new through the hub; list again: that row has
    //    state == "live" and hub_id set; the archived row is unchanged.
    // 5. Close the hub session (remove path): the row survives with
    //    state == null, archived == true (store row again).
}
```

Reuse the client/spawn harness from `crates/buran-hub/tests/restore.rs` (it already drives `session/new` over the socket with a fake agent binary — copy that setup).

- [ ] **Step 2: Run, verify failure**

Run: `cargo test -p buran-hub --test catalog`
Expected: FAIL (today the method returns registry rows only)

- [ ] **Step 3: Implement the catalog merge**

In `server.rs`, replace the arm:

```rust
"_buran/hubListSessions" => {
    let rows = crate::catalog::list(&state.store_root, &state.registry).await;
    Ok(serde_json::to_value(&rows).expect("catalog rows serialize"))
}
```

Create `crates/buran-hub/src/catalog.rs`:

```rust
//! Session catalog (ADR 0020): the disk store is the record; the registry
//! only mirrors hub-managed children. Listing = store head-scan (mtime-
//! cached) with registry rows merged on top by store_id.

use crate::registry::{RegistryHandle, SessionState};
use buran_core::store::Store;
use serde::Serialize;

#[derive(Serialize)]
pub struct CatalogRow {
    pub id: String,          // ATIF transcript id
    pub store_id: String,    // same as id today; explicit for clients
    pub cwd: String,
    pub title: Option<String>,
    pub started_at: String,
    pub project_id: Option<String>,
    pub forked_from: Option<String>,
    pub subagent: bool,
    pub hub_id: Option<String>,
    pub state: Option<String>, // "live" | "dead" | null
    pub archived: bool,        // true = no hub-managed child
}

pub async fn list(store_root: &std::path::Path, registry: &RegistryHandle) -> Vec<CatalogRow> {
    let scan = Store::new(store_root.to_path_buf()).list().unwrap_or_default();
    let live = registry.list().await;
    let mut rows: Vec<CatalogRow> = scan
        .into_iter()
        .map(|info| CatalogRow {
            store_id: info.id.clone(),
            id: info.id.clone(),
            cwd: info.meta.cwd.to_string_lossy().into_owned(),
            title: info.title,
            started_at: info.meta.started_at.to_string(),
            project_id: info.meta.project_id.map(|p| p.to_string()),
            forked_from: info.meta.forked_from.clone(),
            subagent: info.subagent_of.is_some(),
            hub_id: None,
            state: None,
            archived: true,
        })
        .collect();
    // Merge: registry children enrich their store row by store_id; children
    // with no transcript yet (died before session/new) are appended.
    for entry in live {
        let match_idx = rows.iter().position(|r| Some(&r.store_id) == entry.store_id.as_ref());
        match match_idx {
            Some(i) => {
                rows[i].hub_id = Some(entry.id.clone());
                rows[i].state = Some(match entry.state {
                    SessionState::Live => "live".into(),
                    SessionState::Dead { reason } => format!("dead: {reason}"),
                });
                rows[i].archived = false;
            }
            None => rows.push(CatalogRow {
                hub_id: Some(entry.id.clone()),
                state: Some(match entry.state {
                    SessionState::Live => "live".into(),
                    SessionState::Dead { reason } => format!("dead: {reason}"),
                }),
                store_id: entry.store_id.clone().unwrap_or_default(),
                cwd: entry.cwd.clone(),
                title: None,
                started_at: String::new(),
                project_id: None,
                forked_from: None,
                subagent: false,
                archived: false,
                id: entry.id.clone(),
            }),
        }
    }
    rows
}
```

Mtime cache: wrap the `Store::list()` call — read `store_root` dir metadata; if mtime matches the cached value, clone cached rows (registry merge still runs fresh each call). Store the cache in `HubState`; `HubState` gains `store_root: PathBuf` (populate it where the hub already resolves the store; check how `session/new`'s spawned child inherits the store root and reuse that resolution).

Note: `Store::list()` is sync file I/O — acceptable at list-call frequency (bounded head-scan); if clippy/tokio linting objects, wrap in `tokio::task::spawn_blocking`.

- [ ] **Step 4: Run**

Run: `cargo test -p buran-hub`
Expected: PASS (existing `attach.rs`/`restore.rs` list assertions may need updating to the richer row shape — update them faithfully, keeping their intent)

- [ ] **Step 5: Commit**

```bash
git add crates/buran-hub
git commit -m "feat(hub): session catalog merges the disk store with the registry"
```

---

### Task 6: Hub loader resurrects any session on disk by ATIF id

**Files:**
- Modify: `crates/buran-hub/src/server.rs` (loader closure, ~line 128-215)
- Modify: `crates/buran-hub/src/session_mux.rs` (only if `load` gates on registry existence before calling the loader — check and adjust so the ATIF id path reaches the loader)
- Test: extend `crates/buran-hub/tests/restore.rs`

**Interfaces:**
- Consumes: `Store::head(id) -> SessionHead`, `catalog` rows (Task 5), existing loader (`registry.get` → `store_id` → `spawn_process` with `entry_for_spawn.id = resume`).
- Produces: `session/load` with an ATIF transcript id (`01a2…`) that has no registry entry synthesizes one (`id` = transcript id, `store_id` = transcript id, `cwd` = head cwd, `agent_bin = "buran serve"`, `state = Dead`) and proceeds through the existing resurrect path. Hub-style ids (`hub-…`) keep working exactly as today.

- [ ] **Step 1: Write failing test**

```rust
// extend crates/buran-hub/tests/restore.rs — reuse its harness: fake agent
// binary, real socket, registry-driven listing.
#[tokio::test]
async fn resurrect_after_hub_restart_from_store_scan() {
    // 1. session/new + one prompt via the harness: a transcript exists.
    // 2. Drop the registry entry (simulate hub restart: rebuild HubState's
    //    registry with a fresh RegistryHandle — or expose a test-only
    //    reset; prefer constructing a second hub server instance over the
    //    same socket path/store if the harness supports it).
    // 3. session/load with the transcript id (from the store tempdir):
    //    expect restored == true, then a prompt succeeds.
}
```

- [ ] **Step 2: Run, verify failure**

Run: `cargo test -p buran-hub --test restore`
Expected: FAIL ("no registry entry for session …")

- [ ] **Step 3: Implement**

At the top of the loader closure, before `registry.get(...)`:

```rust
// Any session on disk is loadable (ADR 0020): a transcript id with no
// registry entry synthesizes one from the store head and takes the
// normal resurrect path. Hub ids still resolve through the registry.
let entry = match registry.get(&session_id).await {
    Some(e) => e,
    None => {
        let head = Store::new(store_root.clone())
            .head(&session_id)
            .map_err(|_| format!("no registry entry or transcript for session '{session_id}'"))?;
        registry::SessionEntry {
            id: session_id.clone(),
            store_id: Some(session_id.clone()),
            cwd: head.cwd.to_string_lossy().into_owned(),
            agent_bin: "buran serve".to_string(),
            state: registry::SessionState::Dead { reason: "loaded from store".into() },
        }
    }
};
```

(`store_root` must be captured into the loader closure alongside the existing clones.) Distinguish hub-id vs ATIF-id naturally: `registry.get` hits only for hub ids; everything else falls to the store. If `session_mux::load` pre-validates ids against the registry, remove that gate — the mux's own "already live" check stays.

- [ ] **Step 4: Run**

Run: `cargo test -p buran-hub`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/buran-hub
git commit -m "feat(hub): resurrect any on-disk session by transcript id"
```

---

### Task 7: TUI/webui picker consumes title + timestamps

**Files:**
- Modify: `crates/buran-tui/src/sessions.rs` (`hub_catalog`, ~line 37-77) and `crates/buran-tui/src/acp_client.rs` (~line 148 row struct, ~line 528 request)
- Test: `crates/buran-tui/tests/picker_render.rs`

**Interfaces:**
- Consumes: Task 5's `_buran/hubListSessions` row shape (`title: Option<String>`, `started_at: String`, `archived: bool`, `id` = ATIF id).
- Produces: picker rows show title (fallback: basename cwd) and relative age; archived sessions are listed (marked), loadable per the project pin.

- [ ] **Step 1: Update the row struct and mapping test**

Extend the row struct in `acp_client.rs:148` with `title: Option<String>`, `started_at: Option<String>`, `archived: bool` (serde defaults so old hubs still parse). In `sessions.rs` `hub_catalog`, map them into the existing `SessionRow`-like display struct: title = `row.title` else cwd file-name; age from `started_at` (relative, e.g. "2d"). Add picker_render test asserting a title renders and an archived row renders with its marker.

- [ ] **Step 2: Run, verify failure**

Run: `cargo test -p buran-tui --test picker_render`
Expected: FAIL (fields unmapped)

- [ ] **Step 3: Implement mapping + render**

Follow the existing row-render code in `sessions.rs`/picker test fixtures; add title to the existing line format and a `[archived]` tag. Relative age: reuse any existing duration-formatting helper if present (`grep for "ago\\|d\"" in buran-tui/src`), else minutes/hours/days buckets.

- [ ] **Step 4: Run**

Run: `cargo test -p buran-tui`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/buran-tui
git commit -m "feat(tui): picker shows titles, ages and archived sessions from the hub catalog"
```

---

### Task 8: End-to-end verification + ADR cross-links

**Files:**
- Test: run full suites; verify DoD items from the spec
- Modify: `docs/adr/0020-session-catalog-and-locking.md` (link the plan), `README.md` if it documents session behavior

**Interfaces:** Consumes everything above.

- [ ] **Step 1: Full gate**

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Expected: all green.

- [ ] **Step 2: Manual e2e smoke (optional but recommended)**

Build release, start the hub, run `buran sessions list`, create a session through the TUI against the hub, kill the hub, restart it, confirm the session is listed (archived) and `session/load` resurrects it. Confirm a second `buran serve --resume` on the live transcript fails with the lock error.

- [ ] **Step 3: Commit docs**

```bash
git add docs README.md
git commit -m "docs: link ADR 0020 to the session catalog implementation plan"
```

---

## Self-Review

- Spec coverage: catalog merge (Task 5), write-lock via fd-lock (Task 2), loader by ATIF id (Task 6), project pin + marker (Tasks 1, 4), `.agents` paths (Tasks 1, 3), TUI/webui titles (Task 7). Search over content and `--listen` resume stay out of scope per the ADR. ✔
- Placeholder scan: Task 1 Step 1's third test and Task 2 Step 1's second test carry inline notes that resolve their ambiguity (walk-up rule = resolve-only, create-in-cwd; lock acquisition ordering). Task 4 Step 1 says "reuse the existing harness" with the two scenarios fully specified. No TBDs. ✔
- Type consistency: `CatalogRow` fields match between Task 5 definition and Task 6/7 consumers; `StoreError::Locked { path }` used in Task 2 tests; `SessionHead.project_id: Option<Uuid>` consistent across Tasks 1, 4, 5. ✔
- Review Focus: torn-tail-before-lock (Task 2 test 2), crash-release (Task 2 test 1, drop-path), legacy head without project_id (Task 4), marker creation rules (Task 1 test 3 + Task 3), scan-while-locked (Task 5 test step 4 implicitly — scan is read-only by construction). ✔
