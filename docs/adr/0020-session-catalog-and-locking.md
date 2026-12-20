# ADR 0020: Session catalog in the hub and transcript write-locking

- Date: 2026-12-20
- Status: accepted
- Supersedes (partially): the hub registry's role as the only session listing source (ADR 0019, Task 12 behavior)

## Context

The hub's session registry (`crates/buran-hub/src/registry.rs`) is an
in-memory `HashMap` of sessions the hub itself spawned. Consequences:

- A cleanly closed session is `remove`d from the registry — the hub can no
  longer list it or resurrect it, even though its ATIF transcript survives
  on disk.
- A hub restart wipes the registry entirely; `session/load` fails with
  "no registry entry".
- `hubListSessions` carries no title or `started_at` — the TUI picker and
  webui show blank titles, even though titles are already written to the
  transcript head.

Meanwhile the disk store (`buran-core`, ATIF v2.0 JSONL per session, uuidv7
ids) is the canonical, complete record: `Store::list()` does a cheap
head-prefix scan (first two lines per file) and yields id, cwd, title,
timestamps, `forked_from`.

Design decisions settled with the owner:

1. **One hub per machine**, seeing the user's XDG state-dir store.
   "Another hub" contention is rare; the common contender is a standalone
   `buran serve` / TUI opening the same transcript directly.
2. **Real file locking**, not liveness checks — advisory locks have no
   races; a check-and-act design does.
3. **Pin by project, not by path**: a session resumes only inside the
   project it was created in. Projects move between directories (the
   owner has hit this repeatedly), so the pin is a stable project id,
   not a cwd equality check (details below).
4. **The hub never locks.** The hub is a reader (head-scan) and a manager
   (spawns/loads children). The agent — the only writer — takes the lock.
5. **Lock the transcript file itself**, no sidecar lockfile: the
   store-open-on-append path takes an exclusive advisory lock on the same
   fd.
6. **`fd-lock` crate** in buran-core for cross-platform locking
   (Windows `LockFileEx` semantics for free; lock is bound to the
   descriptor, matching the "locked while writer holds it open" model).

## Decision

### 1. Catalog: store-scan merged with the registry (Approach A)

`hubListSessions` (and any other listing surface) is built by merging:

- **Store head-scan** (`Store::list()`): the source of history —
  `{id, cwd, title, started_at, forked_from}` for every transcript on
  disk, archived or not. Cached by directory mtime to avoid re-reading on
  every list.
- **Registry** (unchanged structurally): the source of liveness — which
  sessions have a hub-spawned child, its hub-id, Live/Dead state. Entries
  whose `store_id` matches a scanned transcript enrich that row with
  `hubId`/`state`.

There is no persisted hub catalog and no second source of truth: the
store is the record, the registry only mirrors currently-managed children.

### 2. Write-lock on the transcript file (buran-core)

`Store::open` / `SessionFile` append path takes
`fd_lock::RwLock::try_write()` on the transcript file descriptor and
holds it for the writer's lifetime:

- A second contender (duplicate load, standalone `--resume` on a live
  session) gets a clear error from buran-core — `StoreError::Locked`
  names the transcript path and says it is locked by another writer —
  one enforcement point for every writer, since all writers go through
  the store. The contender's PID is intentionally not in the message:
  obtaining it portably from an advisory lock is a follow-up.
- Readers (hub head-scan, `buran sessions list/export`) never lock and are
  never blocked.
- The OS releases the lock on process death: no stale-lock cleanup, no
  hub-side bookkeeping.

### 3. `session/load` for any session on disk

The hub loader currently requires a registry entry. It changes to accept
an ATIF transcript id directly: when no registry entry exists, the loader
synthesizes one from the store head-scan (`cwd`, `agent_bin = "buran
serve"`, `store_id = id`) and proceeds through the existing resurrect
path unchanged (`spawn buran serve --resume <store_id>`; resume by the
child's transcript id, not the hub id). The pin check moves from cwd
equality to project identity (section 4): a load from a directory whose
project id differs from the head's gets the existing mismatch error.

### 4. Project identity: `project_id` in the head + a project marker

The transcript head carries BOTH a historical `cwd` (where the session
was created; display/reference only, never a lock) and a new
`project_id` — the pin and the grouping key for the catalog.

- A project's identity lives in a marker file **inside the project**:
  `<project>/.agents/project-id` containing a UUID. It moves with the
  directory, so a moved project keeps its session history "attached".
- When a session starts in a directory with a marker, the head records
  that id. Without a marker, one is created on first session in that
  directory (subsequent sessions read the existing one); sessions in
  marker-less directories keep grouping by cwd as today.
- Path convention settled with the owner: the in-project `.agents/`
  directory is buran's project-local state (project-id marker, default
  skills), and the default skills dirs become the emerging ecosystem
  convention — `~/.agents/skills` (global) and `<project>/.agents/skills`
  (project). Root-level files (`buran.config.toml`, `.mcp.json`,
  `AGENTS.md`) keep their established locations.
- Resume (`session/load`, standalone `--resume`): the agent resolves the
  cwd's project id and compares it with the head's. Match → open (even
  at a new path). Mismatch → the existing "belongs to another project"
  error.
- Head records stay append-only: `project_id` is written in the head
  patch at creation; the head line-2 record is the natural place, no
  ATIF format change beyond the extra field.

### Out of scope

- Content search over transcripts (separate effort).
- Resume/fork over HTTP `--listen` mode.
- Any change to the ATIF format.

### Known gaps (accepted, follow-ups noted)

- Concurrent `session/load` of the same archived transcript can
  double-spawn: both children start, but the write lock bounds the worst
  case — the second child dies with `StoreError::Locked`, and the client
  that raced sees the lock error. Mapping that to a friendlier
  "already open elsewhere" message is a follow-up.
- A hub restart with live orphan children (registry state lost while a
  spawned `serve` still holds its transcript lock) makes resurrect fail
  with the lock error. Follow-up: detect the orphan case and surface a
  clearer message instead of the raw lock error.

## Consequences

- TUI and webui pickers get titles and timestamps for free (the listing
  now carries them; `hub_catalog` mapping gains two fields).
- Sessions survive hub restarts and clean closes: everything on disk is
  listable and resurrectable.
- Concurrent writers to one transcript fail fast with a diagnosable
  error instead of interleaving appends.
- The registry's listing role shrinks to liveness mirroring; its data is
  not lost, only demoted.
- Projects can move: history follows the marker, not the path. Old
  sessions created before the marker existed group by cwd until their
  project gains one (accepted gap; a future migration can backfill).

## Open questions

- None blocking. (Title staleness — the store scan reflects whatever the
  head currently holds — is accepted: titles are written once at head
  creation / first-turn update.)
