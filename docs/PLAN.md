# BetterSync — Implementation Plan

A fast, reliable, cross-platform desktop sync client for Nextcloud.
Rust sync engine + native Rust UI with GPUI. License: GPL-3.0-or-later.

---

## 0. Decisions so far

| Topic | Decision |
|---|---|
| Language / UI | Rust everywhere: sync engine plus a [GPUI](https://crates.io/crates/gpui) interface (`gpui-pre`, a published snapshot of Zed's `gpui`, pinned exactly; `gpui-component` for widgets), `tray-icon` for the tray. Switched from Tauri + Svelte on 2026-12-06: one language, no webview, and the UI calls the engine directly |
| License | GPL-3.0-or-later (porting logic from the official client is allowed, with attribution) |
| Sync mode (v1) | Classic full two-way sync. Virtual files come later, on top of the same engine |
| Platform order | macOS first. Windows and Linux are built and tested in CI from day one and polished later |
| v1 features | Two-way sync, **selective sync**, **adopting folders already synced by the official client** |
| Accounts | v1 UI handles one account. The data model supports N accounts from day one (cheap now, expensive to add later) |
| Conflicts | **Ask before syncing.** A conflicted file is paused and left untouched until the user decides |
| Server support | Only Nextcloud server versions that are still maintained. Chunked upload v2 and bulk upload are assumed, with no legacy fallbacks |
| Out of scope for v1 | E2EE, virtual files, Finder/Explorer badges and context menus, multi-account UI, Flatpak |

### Design principles

1. **Never lose data.** If in doubt, pause and ask. Deletions go to the OS trash. A partial or failed remote listing is never read as "deleted".
2. **Do no work when nothing changed.** Use event-driven change detection on both sides, discovery pruned by ETag, stat-only local scans, and hash only when metadata changed.
3. **Parallel by default.** Discovery, transfers and hashing run concurrently with bounded limits.
4. **The reconciler is a pure function.** `(base, local, remote) -> plan` has no I/O, so it can be tested exhaustively, including with property-based tests.
5. **Headless first.** Everything works from a CLI before any UI exists. The UI is a thin client of the engine.

---

## 1. Architecture

```
┌──────────────────────── BetterSync.app (one process) ────────────────────────┐
│                                                                               │
│  ┌────────────────────── apps/desktop (GPUI) ──────────────────────────┐      │
│  │ windows (created on demand, removed when closed), tray (tray-icon), │      │
│  │ notifications, autostart, single-instance                           │      │
│  └─────┬───────────────────────────────────────────────────────────────┘      │
│        │ EngineHandle (async API + broadcast event stream)                    │
│  ┌─────▼──────────────── crates/engine ────────────────────────────────┐      │
│  │ Supervisor ─ per sync folder: FolderRunner                          │      │
│  │   LocalWatcher ─┐                                                   │      │
│  │   RemoteWatcher ┼─► Scheduler ─► Discovery ─► Reconciler ─► Executor│      │
│  │   (notify_push/ │      (debounce,   (local scan,   (pure)    (parallel│     │
│  │    ETag poll)   ┘       coalesce)    remote walk)            transfers)│    │
│  │                         Journal (SQLite, per folder)                │      │
│  └─────┬───────────────────────────────────────────────────────────────┘      │
│  ┌─────▼──────── crates/nc-api ────────┐  ┌──── crates/platform ─────┐        │
│  │ Login Flow v2, OCS, WebDAV, chunked │  │ keychain, paths, trash,  │        │
│  │ v2, bulk upload, notify_push client │  │ FS quirks, power events  │        │
│  └─────────────────────────────────────┘  └──────────────────────────┘        │
└───────────────────────────────────────────────────────────────────────────────┘
          apps/cli (bsync) links the same engine, for development, tests and headless use
```

**One process, not a daemon plus UI.** The engine runs inside the app process behind an `EngineHandle` (a channel-based API). That keeps v1 free of IPC. Because the UI only talks to `EngineHandle`, the engine can move into a separate daemon later. That will be needed anyway when the macOS File Provider extension arrives.

### Repository layout

```
bettersync/
├── Cargo.toml                  # workspace
├── crates/
│   ├── nc-api/                 # Nextcloud protocol client (no sync logic)
│   ├── journal/                # SQLite schema, migrations, typed queries
│   ├── engine/                 # discovery, reconciler, executor, watchers, scheduler
│   ├── platform/               # OS-specific helpers behind traits
│   └── testkit/                # in-memory fake FS + fake server, scenario DSL
├── apps/
│   ├── cli/                    # `bsync` binary
│   └── desktop/                # GPUI app (`bettersync` binary)
├── docker/                     # Nextcloud + notify_push + Redis for integration tests
├── docs/
└── .github/workflows/
```

### Main crates

| Purpose | Crate |
|---|---|
| Async runtime | `tokio` |
| HTTP | `reqwest` (rustls, HTTP/2, connection pooling) |
| WebDAV XML | `quick-xml` + `serde` |
| WebSocket (notify_push) | `tokio-tungstenite` |
| Database | `rusqlite` (bundled, WAL) on a dedicated writer thread |
| File watching | `notify` to start. Direct FSEvents (`fsevent-sys`) later, for replay since the last event ID |
| Secrets | `keyring` (Keychain, Credential Manager, Secret Service) |
| Paths and config | `directories`, `toml`, `serde` |
| Ignore rules | `globset` |
| Unicode | `unicode-normalization` |
| Hashing | `sha1`, `md-5`, `sha2` (whichever checksum types the server advertises) |
| Trash | `trash` |
| Logging | `tracing`, `tracing-subscriber`, `tracing-appender` |
| Errors | `thiserror` in libraries, `anyhow` in binaries |
| Tests | `proptest`, `insta`, `wiremock`, `tempfile` |
| UI | `gpui-pre` imported as `gpui` (pinned exactly: pre-1.0 with breaking changes), `gpui-component` (inputs, lists, trees, tables) |
| Tray | `tray-icon` (AppKit on macOS, Win32 on Windows, D-Bus StatusNotifierItem on Linux, so no GTK) |
| Desktop integration | Small crates per need: notifications, start at login, single instance (chosen in Phase 8) |
| Packaging and updates | `cargo-packager` and its updater (DMG, MSI/NSIS, AppImage, deb, rpm) |

---

## 2. Data model

### Config (`<config_dir>/BetterSync/config.toml`)

```toml
[[account]]
id = "a1"                       # local UUID
server = "https://cloud.example.com"
user_id = "erik"                # DAV user id (may differ from login name)
display_name = "Erik"
# app password lives in the OS keychain under service "BetterSync", key = account id

[[account.folder]]
id = "f1"
local_path = "/Users/erik/Nextcloud"
remote_path = "/"
paused = false
# Selective sync is in the folder's journal (`selective` table), not here.
```

### Journal (one SQLite DB per sync folder, in `<data_dir>/BetterSync/journals/<folder_id>.db`)

Journals are kept **outside** the sync root, so they never get synced and can't be corrupted by sync.

```sql
-- The "base": last state both sides agreed on.
CREATE TABLE items (
  path          TEXT PRIMARY KEY,      -- NFC, '/'-separated, relative to sync root
  kind          INTEGER NOT NULL,      -- 0 file, 1 dir
  -- local identity
  inode         INTEGER,               -- (dev, inode) on unix, file ID on Windows
  local_mtime   INTEGER,               -- ns
  local_size    INTEGER,
  -- remote identity
  file_id       TEXT,                  -- oc:fileid, stable across renames
  etag          TEXT,
  remote_mtime  INTEGER,
  remote_size   INTEGER,
  permissions   TEXT,                  -- oc:permissions (RGDNVWCK…)
  checksum      TEXT                   -- "SHA1:abcd…", content both sides agreed on
);
CREATE INDEX items_inode   ON items(inode);
CREATE INDEX items_file_id ON items(file_id);

CREATE TABLE conflicts   (...);  -- paused items awaiting a user decision (see §7)
CREATE TABLE uploads     (...);  -- in-progress chunked uploads, for resuming
CREATE TABLE errors      (...);  -- per-path errors with retry count and backoff
CREATE TABLE activity    (...);  -- recent operations, shown in the UI (capped)
CREATE TABLE selective   (...);  -- selective sync: excluded, undecided (new and large) and approved folders
CREATE TABLE meta        (key TEXT PRIMARY KEY, value TEXT); -- schema version, root etag, fsevents id, …
```

---

## 3. Sync algorithm

### 3.1 Change detection

**Local side**
- **Startup:** a parallel stat-only walk (`jwalk`-style), compared with the journal on (inode, mtime, size). Files are hashed only when size or mtime changed and the content needs confirming.
- **Running:** `notify` events, debounced (~1 s) and coalesced into a set of dirty paths. Rescan only those subtrees.
- A file is uploaded only when it is **stable**: mtime and size unchanged for about 2 s, and on Windows it can be opened without a sharing violation.
- **Later optimisation:** keep the FSEvents event ID so changes made while the app was off can be replayed on macOS without a full walk.

**Remote side**
- **Primary:** `notify_push` over WebSocket, if the server advertises it in capabilities. Authenticate with the app password and listen for `notify_file`.
- **Fallback:** `PROPFIND Depth:0` on the sync root every 30 s and compare the ETag. Polling slows down when idle or on battery.
- **Discovery:** start at the root. For each directory whose ETag differs from the journal, run `PROPFIND Depth:1` and recurse only into children whose ETags changed. Up to 8 directories are listed concurrently. Unchanged subtrees cost nothing.
- **If any listing fails, that subtree is marked "unknown"** and the reconciler leaves it alone. It is never treated as deleted.

### 3.2 Reconciliation (pure)

Inputs: the base (journal), the local snapshot and the remote snapshot for the affected subtrees. Each side is compared with the base, which classifies each item as unchanged, new, modified, deleted, moved or type-changed.

- **Move detection:** locally by inode, remotely by `oc:fileid`. A local move becomes a server `MOVE`, and a remote move becomes a local rename. Nothing is re-transferred.
- **Content equality short-circuit:** if both sides changed but end up with the same size and checksum, no transfer is needed. Only the journal is updated. This is also how adoption works (§6).
- **Server permissions** are respected. Local edits inside read-only shares are not uploaded. The file is reported, and the user chooses "revert to server version".
- **Selective sync:** excluded remote paths are invisible to the reconciler.
- **Ignore rules:** built-in defaults (`.DS_Store`, `Thumbs.db`, `~$*`, `*.part`, `.~lock.*`, the official client's `.sync_*.db*`, `.owncloudsync.log`, …) plus a user list in the same wildcard format as `sync-exclude.lst`.
- **Output:** a plan, which is a list of ops (`Mkdir`, `Upload`, `Download`, `MoveLocal`, `MoveRemote`, `DeleteLocal`, `DeleteRemote`, `UpdateMetadata`, `Conflict`) plus dependencies between them. Parents are created before children. Moves come before deletes. A delete of a directory waits until everything inside it is resolved.

### 3.3 Safety guards in the reconciler

- **Mass-delete guard:** if a run would delete more than 25 % of the items (or more than 500) on either side, stop and ask in the UI.
- **Lost-root guard:** if the local root or the remote root is missing or empty while the journal is not, stop. Common causes are an unmounted drive or a changed server path.
- **Case clashes:** on case-insensitive filesystems (APFS default, NTFS), two remote names that differ only by case are flagged, and the second is not synced.
- **Unicode:** paths are stored in NFC. Local names in NFD (common on macOS) are mapped and are not seen as new files.
- **Invalid local names** (Windows reserved names and characters, trailing dots or spaces, overlong paths) are flagged and not synced. Long paths use `\\?\`.
- **Symlinks** are not followed and not synced. They are reported once.

### 3.4 Execution

- **Op scheduler** walks the dependency graph with bounded concurrency. Defaults: 6 transfers, 4 metadata ops, and CPU-count hashing workers.
- **Downloads:** `GET` into `<dir>/.~bsync-<id>.part`, verifying `OC-Checksum` if the server sends one. Before the atomic rename, re-check that the local target hasn't changed since discovery. If it has, abort the op and requeue it. After the rename, set mtime, fsync the directory and update the journal in one transaction.
- **Uploads:**
  - Files ≤ 1 MiB are batched through **bulk upload** (`POST /remote.php/dav/bulk`, multipart, with `X-File-Path`, `X-File-MD5` and `X-File-Mtime` per part).
  - Medium files use a single `PUT` with `X-OC-Mtime` and `OC-Checksum`, and `If-Match: <etag>` when overwriting so a newer server version is never clobbered silently.
  - Large files use **chunked upload v2**: `MKCOL /remote.php/dav/uploads/<user>/<id>` with `Destination`, chunk `PUT`s (default 10 MiB, adaptive up to 64 MiB based on throughput, fewer at a time as they grow so memory stays near 64 MiB), then `MOVE .file` with `OC-Total-Length` and `X-OC-Mtime`. Progress is stored in the `uploads` table, so after a restart an upload resumes from the last confirmed chunk.
  - The file is hashed while being read, and it is checked again after upload that it didn't change mid-transfer.
- **Deletes:** local deletes go to the OS trash. Remote deletes go to the Nextcloud trashbin, which is server-side behaviour.
- **Errors** are classified as transient (network, 5xx, 423 Locked, 429), auth (401), fatal-for-item (403, 507 quota, invalid name) or fatal-for-run. Transient errors back off exponentially per path. Auth errors pause the account and ask the user to log in again.
- **Journal updates** happen per completed op, so a crash mid-run loses no progress and the next run continues where this one stopped.

### 3.5 Scheduling

- One sync run per folder at a time. Events that arrive during a run mark paths dirty for the next run.
- A run is a **targeted** sync of dirty subtrees. A full sync happens on startup, after wake from sleep, after a network change, and as a safety net every 6 h.
- Power awareness: pause on low battery or metered network, which is configurable later.

---

## 4. Performance targets

These go into a benchmark suite run in CI (with a dockerised server) and before every release. Results are compared with the official client on the same machine and data.

| Scenario | Target |
|---|---|
| Idle CPU | ~0 %, no periodic wakeups apart from the poll fallback |
| Idle RAM (window closed) | < 30 MB with 100k files tracked |
| Startup with nothing changed, 100k files | < 3 s to "up to date" |
| Remote change notification to download started | < 2 s with notify_push |
| Initial sync of 10k small files | Limited by bandwidth and server, not by the client. Ideally ≥ 5× faster than the official client thanks to bulk upload and parallelism |
| 10 GB single file | Line-rate, resumable, constant memory |

**Measured in Phase 9** with the benchmark suite: startup, idle CPU, notification latency and large files meet their targets; idle memory with 100k files doesn't yet (39–72 MB). Numbers and how to compare with the official client: [BENCHMARKS.md](BENCHMARKS.md).

**Baseline (Phase 0, empty GPUI shell, macOS arm64 release build, 2026-12-06):** tray only 17 MB and 0 % CPU; window open 41 MB and about 0.4 % CPU; binary 5.3 MB. Memory is the physical footprint as `top` reports it. RSS, which also counts shared system libraries, is about 100 MB with the window open. The Tauri dev build tried earlier had about 140 MB RSS in its main process, plus WebKit's separate processes. That was a debug build, so it's only a rough comparison.

---

## 5. Phases and milestones

Each phase ends with something that runs and is tested. Rough durations assume one person part-time and are only estimates.

### Phase 0: Foundations (≈1 week)
1. Create the git repo, Cargo workspace, `rust-toolchain.toml`, `rustfmt` and `clippy` config, a GPL-3.0 `LICENSE`, and a `.gitignore` with `target/`. The repo sits inside the developer's Nextcloud folder, so `target` must be on the official client's ignore list if that client runs (see §8).
2. Set up GitHub Actions: fmt, clippy (`-D warnings`) and tests on macOS, Windows and Linux. Build the GPUI desktop app on all three.
3. Add `docker/compose.yml` with Nextcloud (a maintained release), Redis, MariaDB and notify_push, plus a seed script that creates test users and files.
4. Set up `tracing` with daily rolling log files.
5. Write `CONTRIBUTING.md` and `docs/ARCHITECTURE.md`, starting from this plan.

**Done when:** CI is green on 3 OSes and `docker compose up` gives a working test server with notify_push.

### Phase 1: `nc-api` protocol client (≈2 weeks)
1. **Login Flow v2:** `POST /index.php/login/v2`, open the browser, poll the endpoint, receive `server`, `loginName` and `appPassword`. Store the password in the keychain.
2. **Capabilities** (`/ocs/v2.php/cloud/capabilities`, header `OCS-APIRequest: true`), plus `user_id` from `/ocs/v2.php/cloud/user`. Refuse servers older than the minimum supported version.
3. **WebDAV:** `PROPFIND` with Depth 0 and 1, requesting `getetag`, `getlastmodified`, `getcontentlength`, `resourcetype`, `oc:fileid`, `oc:permissions`, `oc:size`, `oc:checksums`, `nc:lock*` and `nc:is-encrypted`, parsed in a streaming way. Plus `GET` (with Range), `PUT`, `MKCOL`, `MOVE`, `DELETE`.
4. Chunked upload v2 and bulk upload.
5. notify_push client with reconnects and backoff.
6. A typed error enum, retry policy, and user agent `BetterSync/<ver> (<os>)`.
7. CLI: `bsync login <url>`, `bsync ls <path>`, `bsync get` and `bsync put`.

**Done when:** integration tests against the docker server pass for every endpoint, including a 2 GB chunked upload that is interrupted and resumed.

**Status (2026-12-06): done.**
- All Phase 1 integration tests pass against Nextcloud 35 (`crates/nc-api/tests/server.rs`).
- In the 2 GB test, the transfer was killed mid-chunk after 82 of 205 chunks. It resumed from the chunks the server already had and was verified by SHA1. It took 151 s against the local docker server, sending one chunk at a time.
- Login Flow v2 is tested without a browser through the server's app-password login form.
- The Node smoke test is gone. CI is set up to run the Rust tests against Nextcloud 33, 34 and 35. CI hasn't run yet because there's no remote (Q4). All three versions were checked locally on freshly created servers instead.
- Two test-server fixes came out of the Nextcloud 33 run:
  - The seed hook no longer uses `occ files:mkdir`, which 33 lacks.
  - The hook records a first login for the test users. Nextcloud 33 answers 500 when a user's first-ever login arrives as parallel requests, which is a server race and not a client issue.
- Decisions made along the way:
  - TLS uses aws-lc-rs, because rustls deprecated ring for lacking post-quantum key exchange.
  - The user agent stays `BetterSync/…`, with no `mirall` token.
  - Bulk upload sends `OC-Checksum: SHA1:…` and is used only for new files.
  - Development secrets can live in a file (`BETTERSYNC_SECRETS=file`, only with `BETTERSYNC_HOME`).
- Not done yet, and moved to later phases:
  - Parallel chunk uploads and adaptive chunk size (Phase 4, executor).
  - A `wiremock` suite for rare server errors (Phase 9).

### Phase 2: Journal and local layer (≈1.5 weeks)
1. Journal schema, migrations (`user_version`), and a writer thread with batched transactions.
2. Path type `SyncPath` (NFC, relative, validated), and per-OS conversion to and from `OsString`.
3. Parallel local scanner that produces a snapshot (inode, mtime, size, kind).
4. Ignore engine (built-in defaults plus user patterns).
5. Hasher pool.
6. `platform` crate: case-sensitivity probe per volume, trash, keychain wrapper, and file IDs on Windows.

**Done when:** a scan of 100k files is fast and well under the target on an SSD, with unit tests for path normalisation and ignore rules.

**Status (2026-12-06): done.**
- New crates: `sync-path` (`SyncPath`) and `journal` (SQLite schema, migrations, writer thread). In `engine`: `local` (the scanner), `ignore` and `hash`. In `platform`: `fs` (file identity, case probe, trash). A new `bsync scan` command runs the whole local layer on a folder.
- **100k files:** 100,000 files in 1,000 folders are scanned in about 95 ms on an M-series Mac's SSD (10 threads; `cargo test --release -p engine -- --ignored scan_100k`). Reading the same number of items back from the journal takes about 40 ms. That's well under the 3 s budget for a startup with nothing changed. This repository, with 50k files and 12k folders (mostly `target/`), scans in about 0.15 s.
- Unit tests cover path validation and normalization, ignore rules (built-ins, `]`, directory-only, anchored and path patterns, case, bad patterns), journal migrations, batching, moves and subtree queries, and scanner edge cases (symlinks, FIFOs, invalid and non-NFC names, NFC clashes on Linux, unreadable folders).
- Checked on Linux (docker, `rust:1.100`): fmt, clippy `-D warnings` and every test pass, including the NFC-clash test, which can only run on a file system that doesn't normalize. The Windows-only code builds and passes clippy for `x86_64-pc-windows-gnu`; it hasn't run on Windows yet.
- Decisions made along the way:
  - The journal's conflict, error and activity tables are left for the phases that use them: errors in Phase 4, conflicts in Phase 7, activity with the desktop app in Phase 8. Each will arrive as a schema migration.
  - The scanner reports symlinks and special files as problems and never follows them. An unreadable folder makes its contents unknown, never deleted.
  - Trash on macOS uses `NSFileManager`, not Finder. That means no automation permission prompt, but Finder's "Put Back" isn't always offered.
  - The case-sensitivity probe is per volume, not per OS, because APFS, ext4 and NTFS can each be either.
- Not done yet, and moved to later phases:
  - On Windows, file identities currently cost one file open per entry. Reading them in bulk from the directory listing (`FileIdBothDirectoryInformation`) belongs to Phase 9 (hardening and benchmarks). The Windows code hasn't run yet; CI will be the first to run it.
  - The trash wrapper isn't tested automatically, because that would fill the real Trash. It'll be exercised end to end in Phase 4.

### Phase 3: Reconciler (≈2.5 weeks, the core of the project)
1. State and change classification per side.
2. Move detection (inode / fileid) and type changes.
3. A full decision table for every (local change × remote change) pair. Every cell is documented in `docs/RECONCILER.md` and has a named test.
4. Conflict detection (§7), safety guards (§3.3) and selective-sync filtering.
5. Op planning with a dependency graph.
6. `testkit`: an in-memory FS and an in-memory server implementing the same traits as the real ones.
7. **Property tests:** generate random histories of local and remote edits, renames and deletes, then run sync to quiescence. Check that (a) both sides converge, (b) no content that existed is lost without a user decision or going to the trash, and (c) a second sync is a no-op.

**Done when:** the decision table is fully covered and the property tests run thousands of cases clean.

**Status (2026-12-07): done.**
- `engine::reconcile` is the reconciler: a pure `reconcile(input, options) -> Plan`, plus `hash_candidates()` for the files worth hashing before a second, exact pass. How it works, and the full decision table, is in [RECONCILER.md](RECONCILER.md).
- New crate `testkit` (dev-dependency only): an in-memory file system, server and journal, and `World`, which scans, plans and applies plans with strict precondition checks.
- **Decision table:** 59 named tests, one per cell (`crates/engine/tests/decision_table.rs`). Each one also runs the plan to quiescence and checks that both sides agree.
- **Property tests:** random histories of edits on both sides, on case-sensitive and case-insensitive disks, plus edits made while a plan runs. Checked: no refused op, quiescence, a second run that plans nothing, convergence, completeness and no lost content. 100,000 cases per property pass in about 50 s (release build); the default run is 512.
- **Speed:** reconciling 101k items takes about 0.17 s when nothing changed and 0.36 s when everything is new (M-series Mac, release build).
- Checked on Linux (docker, `rust:1.100`): fmt, clippy `-D warnings` and every test pass.
- Decisions made along the way:
  - Q1 and Q2 ask (§7, §8). So does every other "deleted on one side, changed or moved on the other" case, including a file moved into a folder the other side deleted. A move counts as a change.
  - A plan never deletes what it can't see: subtrees that couldn't be read are left alone and make the plan incomplete, and a remote folder delete carries the folder's ETag (`If-Match`). When the plan's own earlier ops changed something inside that folder, the ETag is unknown in advance, so the executor lists the folder again before deleting it.
  - The mass-delete guard (§3.3) trips at more than 500 deletions, or more than 25 % of the journal **and at least 10**. Without the minimum, deleting 2 of 5 files would trip it.
  - A guard doesn't empty the plan: the full plan comes back with the guard set, so the UI can show what would happen.
  - Items blocked by a conflict or problem elsewhere are listed as `held`, so the UI can say what they wait for.
- Not done, and why:
  - The executor traits that `testkit` will implement arrive with the executor in Phase 4. Until then `testkit` has its own model executor, which the real one must match.
  - `insta` snapshots of plans (§6) were skipped: the table tests assert the ops directly, which reads better and doesn't go stale silently.

### Phase 4: Executor and one-shot sync (≈2 weeks)
1. Op runner with a concurrency limit, cancellation and progress events.
2. Atomic downloads, guarded uploads (`If-Match`), bulk and chunked routing, and resumable uploads.
3. Error classification and per-path backoff.
4. `bsync sync <local> <remote>` for a one-shot run with a progress bar.
5. Integration tests: real server plus a temp dir, scripted scenarios, and fault injection through a proxy that drops connections and returns 5xx, 423 or 507.

**Done when:** the CLI can do an initial sync of a real account and then incremental runs. Killing the process at any point and rerunning finishes correctly.

**Status (2026-12-07): done.**
- New in `engine`:
  - `remote`: the `Remote` trait, and `DavRemote` over `nc-api`.
  - `discovery`: ETag-pruned remote listing.
  - `exec`: the executor.
  - `sync`: `sync_once`, one whole run.
- New in `testkit`: `MemRemote` and `Faulty`, which injects failed calls, lost answers and crashes into any `Remote`.
- New in `journal`: migration 2 (`pending_downloads`, `errors`).
- New in `platform`: `rename_noreplace`.
- New CLI command: `bsync sync LOCAL REMOTE [--exclude FILE] [--yes] [--dry-run] [--retry-now]`.
- How the executor works is in [ARCHITECTURE.md](ARCHITECTURE.md#executor).
- **Kill at any point:**
  - `crates/engine/tests/executor.rs` runs a scenario of edits, renames and deletes on both sides. It fails the run at every server call in turn: as a lost answer, a crash before the call, a crash after it and a 500. Each time, the next runs must end exactly like an uninterrupted run, with no conflicts.
  - The same test runs against the docker server (`crates/engine/tests/server_sync.rs`) on 12 sampled calls, and passes. It takes about 15 minutes, because each case is a full scenario against docker; `BETTERSYNC_ALL_FAULTS=1` tries every call.
  - `bsync sync` was killed with `kill -9` 30 times during a 40 MB, 600-file sync. Rerunning finished the job, and a fresh copy downloaded from the server is byte-identical.
- **Speed (local docker server, M-series Mac):**
  - A first download of 604 files and 60 MB into an empty folder took 5.0 s.
  - The second run only records the server's new folder ETags. The run after that, with 623 items and nothing changed, lists one folder and takes about 30 ms.
- Checked on Linux (docker, `rust:1.100`): fmt, clippy `-D warnings` and every test pass, including `renameat2(RENAME_NOREPLACE)`.
- Found against the real server:
  - Nextcloud rejects `If-Match` on folder deletes (always 412). The executor compares the folder ETag itself.
  - Nextcloud keeps no checksum for bulk uploads or browser uploads. A file new on both sides, with the same size and no server checksum, is now downloaded and compared instead of becoming a conflict. Without this, a killed bulk upload left conflicts.
  - Parallel bulk requests into the same folders time out on the server's database locks. They're now limited to 2 at a time.
  - Requests from a killed client keep running on the server and can hold locks (423) for a while. Those paths wait for their backoff; `--retry-now` skips it.
- Decisions made along the way:
  - Fault injection sits at the `Remote` trait, not in a TCP proxy. That makes every call addressable by number, crashes included, and the same faults run against the real server.
  - The in-memory `MemRemote` copies the server quirks found here, so the fast tests catch them too.
  - Q1 and Q2 stay "ask" (Phase 3).
- Not done, and moved to later phases:
  - Adaptive chunk size: chunks are a fixed 10 MiB, raised only to stay under the server's chunk count limit (Phase 9, done there).
  - A test that kills the CLI process itself is manual for now. The automated tests drop the run at the `Remote` boundary, which is the same thing for the engine.
  - The server version of "kill a big first sync at random moments" (`killed_at_random_moments_a_first_sync_still_completes`) is `#[ignore]`d. Against docker, it hadn't settled minutes after 8 kills, and it isn't known yet whether that's only the server working through the killed runs' requests (Phase 9).
  - The second run after a sync still plans metadata-only records (new folder ETags, the permissions of files that were bulk uploaded). It changes nothing on either side.

### Phase 5: Continuous sync (≈1.5 weeks)
1. `FolderRunner`: local watcher, remote watcher (notify_push or ETag poll), and the debouncing scheduler.
2. Targeted sync of dirty subtrees, and full sync on startup, wake and network change.
3. Network reachability and sleep/wake hooks (via `platform`).
4. `bsync daemon` runs the engine in the foreground with live logs.

**Done when:** a soak test (24 h, with random edits on both sides from a script) ends converged with no errors and idle CPU near zero between events.

**Status (2026-12-07): done, except the 24-hour soak.** The soak tests are written and pass in short runs (below). The 24 h run is still to do.
- New in `engine`:
  - `watch`: `LocalWatcher` (the `notify` crate) and `PushWatcher`.
  - `runner`: `FolderRunner`, the debouncing scheduler with polling, follow-ups and periodic full syncs.
  - `sync`: targeted runs (`LocalScope::Dirs`) and holding back files that are still being written (`min_age`).
- New in `platform`: `events` (`SystemWatch`: wake and network change).
- New CLI command: `bsync daemon LOCAL REMOTE [--exclude FILE] [--yes]`.
- How it works: [ARCHITECTURE.md](ARCHITECTURE.md#continuous-sync).
- **Tests:**
  - `crates/engine/tests/runner.rs` runs the runner with the real file watcher on a temp folder and the in-memory server. It covers a full first run then targeted runs, polling, push triggers, a burst of 200 files (at most 4 runs), a file being written (held back, then uploaded whole) and idling (no runs). It takes about 3 s.
  - The targeted runs have their own tests in `executor.rs`: only dirty folders scanned; server changes scanned, so an unreported local edit becomes a conflict, not an overwrite; moves between folders; deleted folders.
- **Soak:**
  - `soak_with_random_edits_on_both_sides` (in memory) passed for 3 minutes.
  - `soak_with_the_runner` (docker server, real watcher, notify_push, another client editing) passed for 60 s.
  - Both are `#[ignore]`d; `BETTERSYNC_SOAK_SECS` sets the length. The 24-hour run (`BETTERSYNC_SOAK_SECS=86400`) hasn't been done yet.
- **Measured** with `bsync daemon` against the local docker server:
  - A server change reaches the local folder in about 1.5 s (target: under 2 s).
  - A local change reaches the server in about 3.4 s: the 1 s debounce, plus 2 s for the file to settle.
  - Idle: 0.01 s of CPU in 50 s, with 31 MB resident.
- Decisions made along the way:
  - A targeted run still reconciles the whole folder. It scans only the dirty folders and those whose contents changed on the server, and takes the rest from the journal. Moves between folders and the safety guards keep working that way.
  - Wake and network changes are noticed by a once-a-minute snapshot comparison (clocks, IP addresses), not by native OS notifications yet. That's the only timer when notify_push is connected.
  - Transient errors now back off from 10 s instead of 1 minute. A file another client is writing is locked (423) for a moment, and the soak test hit that.
  - A first sync creates a missing server folder too.
- Not done, and moved to later phases:
  - The 24-hour soak.
  - Native wake and network notifications, and pausing on battery or a metered network (§3.5); both are Phase 9 (low battery is done there).
  - Replaying FSEvents since the last run (§3.1), for a faster startup on macOS (Phase 9).
  - Several folders and accounts at once (`Supervisor`, `EngineHandle`); these arrive with the desktop app (Phase 8).

### Phase 6: Selective sync and adoption (≈2 weeks)
1. **Remote tree browsing API** (lazy `PROPFIND`, with folder sizes from `oc:size`) for the selection UI.
2. **Excluding a folder that is already synced:** if nothing local is unsynced, move the local copy to the trash. Otherwise ask.
3. **Including a folder:** download it on the next run.
4. **New-remote-folder rule:** new remote folders larger than a threshold (default 500 MB) need confirmation before they are downloaded. This is configurable.
5. **Adoption of an existing folder:**
   - If an official-client journal (`.sync_*.db`) exists in the folder, read its `metadata` table (path, inode, mtime, size, etag, fileid, checksum) to seed BetterSync's journal. No hashing and no transfers are needed.
   - Otherwise, match by path, size and mtime against a full remote listing. Where the server provides checksums, verify by hash. Where they match, write a base entry. Anything that differs becomes a normal change or a conflict.
   - The official client must be quit first (detect it and warn), because two clients on one folder will corrupt each other.
6. **Import from the official client's config** (`nextcloud.cfg`, an INI file): server URLs, folder pairs and selective-sync lists. The user logs in again through Login Flow v2, since its app password isn't reused. Where the config lives:
   - **macOS, current (sandboxed) builds:** `~/Library/Containers/com.nextcloud.desktopclient/Data/Library/Preferences/Nextcloud/`. macOS protects this folder (App Data protection), so other apps get "Operation not permitted". BetterSync has to trigger the system consent prompt, or ask the user to pick the file in an open panel. Older builds used `~/Library/Preferences/Nextcloud/`, so check both.
   - **Windows:** `%APPDATA%\Nextcloud\`
   - **Linux:** `~/.config/Nextcloud/`

   The journal `.sync_*.db` is in the sync root itself and isn't protected. A read-only *copy* of a real one (the developer's own `~/Nextcloud/.sync_*.db`) is a good test fixture for the adoption importer.

**Done when:** adopting a 50k-file folder synced by the official client finishes with zero transfers, and selective-sync changes behave correctly in integration tests.

**Status (2026-12-07): done, except a 50k-file adoption against a real server** (measured in memory; see below).
- New in `engine`:
  - `selective`: exclude (local copy to the trash, or kept), include, browsing with sizes and states, and the undecided state for new large folders.
  - `adopt`: import from the official client's journal, finding that journal, and a check against the server.
  - `official_config`: the official client's `nextcloud.cfg`.
  - `sync`: the selection is read from the journal at the start of every run. New options: `new_folder_limit` (500 MB) and `adopt` (size and modification time decide when there's no checksum). `Report.new_large_folders` lists the folders held back.
- New in `journal`: migration 3 (the `selective` table) and `official`, a read-only reader for the official client's journal.
- New in `platform`: `official` (is the official client running, where its config is).
- New CLI commands: `bsync folders`, `exclude`, `include`, `adopt` and `official`, plus `--new-folder-limit` on `sync` and `daemon`.
- How it works: [ARCHITECTURE.md](ARCHITECTURE.md#selective-sync) and [Adoption](ARCHITECTURE.md#adoption).
- **Tests:**
  - `crates/engine/tests/selective.rs` covers excluding (trashed or kept, nothing deleted on the server, nothing synced afterwards), unsynced files being reported, including (folders above it listed again), a kept copy matched when included again, new large folders (held, found once, moved folders not held, let in, left out), browsing, and the refusals.
  - `crates/engine/tests/adopt.rs` covers the official journal (nothing transferred or hashed, the selective lists taken over), files changed while neither client ran, adoption without a journal, refusals, and a journal from another server.
  - The scale test adopts 3,000 files by default; with `BETTERSYNC_ADOPT_FILES=50000` it adopts 50,000 with zero transfers and zero hashing (import 0.14 s, first sync 0.7 s, release build).
  - `import_a_real_official_journal` (`#[ignore]`d) read a copy of the developer's real journal: 99,984 files and 17,262 folders in 1.1 s. 89,447 files were as recorded; the rest had changed since the official client last ran.
  - End to end with `bsync` against the docker server: exclude (refused with an unsynced file, then trashed), include, a 2.4 MB folder held under `--new-folder-limit 1` and then included, and adopting a `cp -Rp` copy with no transfers.
- Decisions made along the way:
  - The selective-sync lists live in the journal, not in `config.toml` (`excluded_remote` is gone from the config).
  - The new-large-folder rule also applies to a first sync. A folder that is already on this computer isn't held back.
  - A wrong official journal (another server or folder) is detected by file ids at the top of the folder, and the import is undone.
  - The test server's file ids are plain numbers now, like Nextcloud's `oc:fileid`.
- Not done, and moved to later phases:
  - The import of `nextcloud.cfg` lists accounts and folders and the commands to run; it doesn't log in or set anything up. The setup wizard does that in Phase 8.
  - Getting macOS's consent to read the sandboxed config, or an open panel to pick it, is Phase 8 (the CLI takes `--config`).
  - Adopting a 50k-file folder was measured in memory, and adoption end to end only with a small folder. A 50k-file adoption against a real server hasn't been run yet.

### Phase 7: Conflict handling, "ask" mode (≈1 week)
See §7 for the policy. Build the conflict store, the staging of server versions, and the resolution ops (`KeepLocal`, `KeepServer`, `KeepBoth`), exposed through `EngineHandle` and the CLI (`bsync conflicts`, `bsync resolve`).

**Done when:** every conflict cell in the decision table has an integration test that also covers each resolution.

**Status (2026-12-07): done.**
- New in `engine`:
  - `conflicts`: recording conflicts after every run, staging the server's version, and `resolve(folder, remote, opts, path, KeepLocal | KeepServer | KeepBoth)`.
  - `sync`: a new `conflict_stage` option (where server versions are staged).
  - `reconcile`: a base row may be missing one side's state, which means "not on that side yet". The run creates the item there; it isn't read as a deletion.
- New in `journal`: migration 4 (the `conflicts` table), `Journal::conflicts()`.
- New in `platform`: `device_name()`, used in the names of conflict copies.
- New CLI commands:
  - `bsync conflicts LOCAL REMOTE` lists conflicts from the journal, with no network needed.
  - `bsync resolve LOCAL REMOTE PATH --keep local|server|both` resolves one, then syncs.
  - `sync` and `daemon` stage server versions under `<data>/conflicts/`.
- How it works: [ARCHITECTURE.md](ARCHITECTURE.md#conflicts).
- **Tests:**
  - `crates/engine/tests/conflicts.rs` has 34 tests. Each one creates the conflict, checks that it's recorded and that the item is paused while the rest keeps syncing, resolves it, syncs, and checks that both sides agree with nothing left over. Cells covered:
    - both edited
    - both created (file/file and file/folder)
    - edited here and deleted on the server, including inside a deleted folder
    - deleted here and edited on the server, including inside a deleted folder, and a folder moved on the server
    - type changed, both ways
    - renamed differently
    - name clash
  - Each cell is tested with every choice, or with the refusal where a choice makes no sense. The tests also cover staging (the copy follows new server edits, and is removed once resolved), a conflict fixed by hand being forgotten, and resolving acting on the latest local edit.
  - End to end with `bsync` against the docker server: a both-edited conflict was listed with its staged copy, then resolved with `--keep both` (the copy reached the server) and with `--keep local`.
- Decisions made along the way:
  - Resolving transfers nothing itself. It edits the base, and at most trashes or renames the local item, so the next ordinary run does the work, with all the executor's checks (If-Match, unchanged-file guards, trash).
  - "Keep both" renames this computer's version to `name (conflict <device> <YYYY-MM-DD HHMMSS>).ext` (UTC) and keeps the server's version under the original name.
  - Choices that make no sense are refused with a reason:
    - keep both for an item deleted here, or for one item renamed two ways
    - keep mine for a local file where the server has a folder (that would delete server files this computer never saw)
    - anything but keep both for a name clash
  - A move cycle is resolved by hand, by renaming or moving one of the items.
  - Server versions over 1 GiB aren't staged.
- Not done, and moved to Phase 8:
  - `EngineHandle` (resolving from the desktop app) and conflict notifications.

### Phase 8: Desktop app (GPUI) (≈3.5 weeks)
Phase 0 already has the shell: a GPUI window that is removed when closed, a tray icon whose menu drives the app through a channel (no polling), and `secondary-q` / `secondary-w` shortcuts.
1. App shell:
   - Tray icon with a status-dependent icon (synced, syncing, paused, error, conflict).
   - A tray popover window: borderless, positioned under the tray icon using the icon's screen rectangle from `tray-icon`'s click events.
   - Single instance, start at login and OS notifications, each via a small crate or a little platform code.
   - Windows are created on demand and removed when closed (already the case).
   - Pick a theme and widgets: `gpui-component`, with light and dark themes that follow the system.
2. The UI holds an `EngineHandle` directly. Engine events go into GPUI entities, which call `cx.notify()` to re-render. No serialisation layer.
3. Screens:
   - **Popover:** overall status, current transfers, recent activity, a conflicts banner, pause/resume, "Open folder", "Open in browser" and Quit.
   - **Setup wizard:** server URL, Login Flow v2 in the browser, then pick a local folder. If the folder looks like one synced by the official client, offer adoption. Then the selective-sync tree.
   - **Settings:**
     - Account: user, quota, log out.
     - Folders: add or remove, pause, selective-sync tree.
     - Network: bandwidth limits, proxy.
     - General: start at login, notifications.
     - Advanced: ignore patterns, mass-delete threshold, export a debug bundle (logs plus anonymised journal stats).
   - **Conflicts:** a list. Each entry shows local and server metadata side by side, "Show in Finder" for both versions, and Keep mine, Keep server or Keep both.
   - **Errors:** per-path errors with reason and retry.
4. macOS details: `LSUIElement`, so there's no Dock icon while only the tray is shown; template tray icons for light and dark menu bars (already in Phase 0); Login Items via `SMAppService`.
5. Accessibility: check what GPUI offers for screen readers and keyboard navigation at that time, and fill gaps where we can. GPUI is weaker here than a webview.

**Done when:** a new user can go from install to a synced folder without the CLI, and memory with the window closed is within the target.

**Status (2026-12-07): the walk-through is done; the memory target is met with the tray only, not after a window was open (see Measured).** The walk-through went from a fresh start to a synced folder without the CLI, against the Docker test server:
- Login Flow v2: the wizard moved on by itself after the grant in the browser.
- The official client's folder was offered for adoption.
- The folder tree showed sizes, and the folders left out weren't downloaded.
- A second start showed the running app.
- In Settings: including a folder live, and pause, which persisted.
- A conflict was resolved with Keep both, leaving both versions on both sides.
- A failed file was shown in the Errors window, and Retry now uploaded it once fixed.

The walk-through found two engine bugs, both fixed and covered by `a_failed_item_does_not_hold_up_other_changes` in `crates/engine/tests/runner.rs`:
- A path waiting for its error backoff held back every run of its folder, including other changes and "retry now". The runner now queues what such a run left for later, and only a stopped run waits.
- A targeted run (one directory, from the watcher) cleared the errors of paths it never looked at, so they vanished from the Errors window. Errors are now only cleared under the directories a run scanned.
- **UI base:** `gpui-pre` 0.3.16 (a published snapshot of Zed's `gpui`, imported as `gpui`) with `gpui-component` 0.13.0, both pinned exactly. They replaced the Phase 0 `gpui` 0.2: `gpui-component` needs the newer API.
- New in `engine`:
  - `supervisor`: `EngineHandle` runs every folder in the config, each as a task on the engine's own runtime. It publishes one status (accounts, folders, transfers, activity, overall state) through a `watch` channel, and events (new conflicts, safety checks, lost logins) through a `broadcast` channel. Its calls cover accounts, folders, pausing, conflicts, errors and selective sync. It also has `browse` (a server's folders before the folder is added). `NewFolder::exclude` leaves folders out from the first sync.
  - `backend`: the `Backend` trait (connect, keep and forget app passwords). `DavBackend` is the real one; the tests use an in-memory one.
  - `runner`: a per-folder lock (the UI's selective-sync and conflict changes wait for a run to end), and `Confirm` / `RetryNow` triggers. `exec` reports planned transfers for progress. `SyncOptions::mass_delete` makes the safety threshold configurable.
- New in `platform`: `instance` (one app per user; a second start shows the first) and `autostart` (LaunchAgent, Run key, XDG autostart).
- **The app** (`apps/desktop`):
  - Tray icon with a badge per state, a menu, and a popover under the icon: status, banners for what needs the user, transfers, recent activity, actions.
  - Setup wizard:
    - server, then Login Flow v2 in the browser
    - local and server folder; a folder the official client syncs is offered for takeover (`adopt`)
    - a lazy folder tree for what to sync
  - Logging in again checks that the login is for the same user.
  - Settings tabs:
    - Account: quota, log out (revokes the app password).
    - Folders: pause, sync now, choose what syncs, remove, "sync anyway" past a safety check.
    - General: start at login, notifications.
    - Network: proxy.
    - Advanced: safety threshold, large-folder limit, ignore patterns, debug bundle.
  - Conflicts window: both versions side by side, each can be shown in Finder, and Keep mine, Keep the server's or Keep both.
  - Errors window: each failed path with its reason and the next retry, and "Retry now".
  - OS notifications for conflicts, safety checks and lost logins.
  - Light and dark themes follow the system.
  - `apps/desktop/macos/bundle.sh` builds an unsigned `BetterSync.app` with `LSUIElement`. On macOS, notifications only work from a bundle.
- **Accessibility:** `gpui-component` exposes controls through AccessKit. Icon-only buttons and text fields got explicit accessible names. The tray menu is native. Not checked yet with VoiceOver.
- **Tests:** `crates/engine/tests/supervisor.rs`, 7 tests:
  - configured folders start and sync
  - folders are added and removed, with overlap refused
  - folders are left out from the start
  - pausing
  - conflicts announced and resolved
  - lost logins and connections
  - the safety check waiting for a confirmation
- **Measured** (macOS arm64 release build, physical footprint):
  - Tray only, one account, no folders: 18 MB, the same as Phase 0.
  - Tray only, with the walk-through's synced folder: 21 MB, now 18 MB (see the log queue below). Within the 30 MB target.
  - With Settings open: 51 MB, now 48–49 MB, of which 13–20 MB are the window's GPU surfaces.
  - After a window was open and closed again: 34–35 MB, now 31–32 MB, still over the target. It stays flat over more open/close cycles (31, 32, 32 MB), so it's a one-time cost, not a leak.
  - The 4 MB block was ours: `tracing-appender`'s log queue, 128k lines of 32 bytes, allocated and written in full at start. `platform::logging` now caps it at 8192 lines (256 KB), which saves 3–4 MB for the CLI and the app, with or without a window.
  - What the window leaves behind, about 14 MB over tray only. Found by diffing `leaks --outputGraph` heap snapshots (with `MallocStackLogging`) from before the window opened and after it closed, plus `footprint` and `vmmap -summary`:
    - Malloc heap, +8 MB:
      - About 3.5 MB is new live objects, almost all from the system frameworks' one-time setup: Objective-C method caches, Swift metadata, CoreFoundation, CoreGraphics, ColorSync and CoreText. Our code and gpui keep about 300 KB, plus gpui's app-wide element and event arenas (`App::element_arena`, `event_arena`, 1 MB each), which stay touched once a window has drawn.
      - The rest is free space inside dirty pages (the default zone is 37–46 % fragmented). `malloc_zone_pressure_relief` frees nothing, because no whole 16 KB page is empty.
      - mimalloc as the Rust allocator was tried and made it worse (35 MB): the system zone kept 14 MB dirty, because the churn comes from AppKit and CoreFoundation, not from Rust. mimalloc's arena added another 6.5 MB. Removed.
    - gpui's Metal instance buffer pool, 2.5 MB (`InstanceBufferPool` in `gpui-pre-apple`): it only ever grows, and `MacPlatform` keeps it privately.
    - Framework data pages dirtied when AppKit, Metal and AccessKit set up a window (`__DATA`, `__DATA_DIRTY`, `__AUTH`), about 2.5 MB. Also AppKit's CoreUI and CG image caches for window chrome, about 1.7 MB. These are the system's.
  - None of this can be released from the app without forking gpui: gpui has no public call to shrink its arenas or the buffer pool, and the rest belongs to the system. If gpui released its arenas and the pool when the last window closes, that would save about 4 MB, leaving 27–28 MB. Another way to get there is to run the windows in a separate process, so that the tray process never loads the UI stack. That is a larger change.
- The binary grew from 5.3 MB to 29 MB:
  - The widgets, icons and AccessKit roughly triple it.
  - Using `gpui-component`'s text field adds its whole editor engine.
  - A plain field of our own would cut that, if size matters.
- Not done:
  - Bandwidth limits: the engine has no throttling, and Settings has no Network tab until there is something to set.
  - Login Items via `SMAppService`: start at login uses a LaunchAgent for now.
  - The idle-memory target with 100k files.
  - The idle-memory target after a window was open: 31–32 MB against 30 MB. What stays is the system frameworks' heap and data pages, plus gpui's arenas and Metal buffer pool, which gpui keeps privately (see Measured). Options: ask gpui to drop the arenas and the pool when the last window closes, or move the windows into a separate process.
  - OS notifications: macOS refuses them for the unsigned bundle (`UNErrorDomain` error 1). They need the signing of Phase 10.
  - A VoiceOver pass.
  - The safety threshold and large-folder limit apply from the next start.

### Phase 9: Hardening (≈2 weeks, continuing after)
1. Fuzz the WebDAV XML parser and the path conversion (`cargo-fuzz`).
2. Platform edge cases: case clashes, NFD names, Windows reserved names and long paths, read-only shares, files locked by other apps, disk full, quota exceeded, server in maintenance mode (503), expired or revoked app password.
3. A benchmark suite (§4) and a comparison against the official client.
4. A dogfooding period on your own account.

**Status (2026-12-07): fuzzing, the edge cases, the benchmark suite, adaptive chunks, locked files, the mock-server error tests and holding back on low battery are done; the comparison with the official client, re-measuring at 100k files, and dogfooding are not.**
- **Fuzzing** (`fuzz/`, cargo-fuzz on nightly, its own workspace; see [fuzz/README.md](../fuzz/README.md)): five targets for PROPFIND listings (also checking that the result doesn't depend on how the body is split into chunks), error bodies, hrefs, `SyncPath` and Unix local names. Seeds include real responses from the Docker server. Two minutes per target found nothing. Writing the href checks led to a fix first: hrefs are decoded segment by segment, and a decoded `/`, `.` or `..` is refused.
- **Edge cases:**
  - **Revoked or expired app password while running:** a 401 in a run, in discovery or in the poll ends the runner (`RunEnd::NeedsLogin`). The folder shows "log in again" and stops calling the server until the account is added again. The CLI daemon says to log in again.
  - **Maintenance mode** (checked against a real server: 503 with `ServerMaintenanceMode`, `status.php` says `"maintenance":true`): stops the run without retrying inside it, shows "the server is in maintenance mode" as retrying, and tries again with a growing delay. When connecting, a 503 from the capabilities is checked against `status.php`.
  - **Server storage full (507) and local disk full:** the rest of the run goes ahead. Uploads (or downloads) at least as large as the smallest that didn't fit fail at once instead of being sent. The folder counts them separately, the popover has a banner for each, and they're retried after at most 30 minutes.
  - **Names that can't exist somewhere:**
    - longer than the local file system allows (255 UTF-16 units on macOS and Windows, 255 bytes on Linux; 100 CJK characters fit the server but not a Linux disk)
    - Windows device names with superscript digits (`COM¹`–`³`, `LPT¹`–`³`), `CONIN$`, `CONOUT$`
    - names the server forbids, from its capabilities (Nextcloud 30+). Nextcloud 35 answers `.htaccess` with a 500, which would otherwise be retried for ever.

    They are listed, not retried, and not deleted.
  - **Case clashes:** final sigma (`ς`) now clashes with `σ`, as on APFS and NTFS. A new local `readme` and a new server `README` on a case-insensitive disk: `readme` is uploaded (the server tells them apart), `README` stays on the server and is listed as a case clash; nothing is overwritten (test `names_new_on_both_sides_that_differ_in_case_are_both_kept`).
  - **What can't be synced is shown:** a "Not synced" list in the Errors window, a popover banner and a count per folder, each with the reason (symbolic links, invalid names, server entries without a file id or not in NFC, folders kept because of them). A server entry that can't be used now holds only its own place, not its whole folder. A local name that can't be uploaded keeps its folder from being deleted when the server deletes it.
  - **No trash available** (a network volume): files the server deleted are deleted outright; a folder only if empty, otherwise it's kept and reported.
  - **Tests:** executor tests for a full server, a full disk, maintenance mode, a name too long, names the server refuses, unusable server items and unsyncable local names; supervisor tests for a revoke while running, maintenance and a full server, and the not-synced list; runner tests for a revoke at the next run and at the next poll; a real-server test that `.htaccess` is listed, not retried.
- **Benchmarks** (`cargo run --release -p engine --example bench`; see [BENCHMARKS.md](BENCHMARKS.md)): upload, download, startup, idle, notify latency and a large file, against the Docker server. The datasets live on the server, so the official client can sync the same folders; BENCHMARKS.md has the commands for its `nextcloudcmd`, and `scripts/bench-appear.sh` times server changes for either client. The test server's database no longer flushes to disk on every commit: under Docker Desktop that made a single PUT take 1.4 s instead of 0.23 s, and the benchmarks measured the database.
- **Measured** (macOS arm64, release build, against the Docker server; details in [BENCHMARKS.md](BENCHMARKS.md)):
  - Startup with 100k files and nothing changed: 2.47 s (target < 3 s).
  - Idle CPU with 100k files: 0.03 %, no runs in 60 s (target ~0 %).
  - Server change to download started: 1.55 s (target < 2 s); 1 s of it is the runner's debounce.
  - 1 GB file over localhost: 332 MB/s up, 497 MB/s down, peak memory 41–43 MB.
  - Small files: 10k uploaded in 72 s (138 files/s) and downloaded in 85 s (118 files/s); 100k downloaded in 917 s. A single PUT takes the server 0.23 s, so these are mostly server time.
  - **Idle memory with 100k files: 39–72 MB, over the 30 MB target.** Only about 3.4 MB of it is live heap. The rest is free memory the allocator keeps after the startup run's peak of about 240 MB (2.3 KB per file); `malloc_zone_pressure_relief` releases none of it.
  - **A run at 100k files costs about 2.4 s of CPU** even when it only checks the server, because it loads the journal and reconciles the whole folder.
  - Both were measured before the change below and need re-measuring.
- **Cheaper runs** (after the measurements above): a run now holds only what can change its plan. `reconcile::trim` leaves out the contents of folders settled on every side (same path, kind and recorded state, all the way down) before reconciling, and fills in from the journal what is known to be as in it only where that matters. Discovery no longer copies unchanged server folders out of the journal, a targeted run no longer copies the unscanned local side, and it doesn't read journal rows inside unchanged, unscanned server folders (`Journal::all_except`). The journal's items and the local scan are held once each, in vectors sized up front. Measured per file with a counting allocator against the in-memory server (`crates/engine/tests/run_cost.rs`, under a second): a full run with nothing changed went from 1.8 KB and 81 allocations to 0.37 KB and 17, a server check from 1.7 KB and 71 allocations to a flat 25 KB, a run with one change on each side from 1.7 KB to under 10 B. A property test checks that trimming never changes a plan (`convergence.rs`, about half the random cases have something to leave out). Details in [BENCHMARKS.md](BENCHMARKS.md#cost-of-a-run).
- **Later the same day** (on battery, so no benchmarks or Docker runs):
  - **Locked files (423):** retried like any transient error, and the error says who holds the lock, from the files_lock properties: "locked by Ann", "open in Nextcloud Office by Ann". Test `a_file_locked_on_the_server_waits_and_says_who_has_it` (an edit, a new version and a delete of locked files).
  - **Adaptive chunk size:** each new chunked upload sizes its chunks for about 10 s at the rate measured on earlier chunks, from 10 up to 64 MiB, and sends fewer at a time as they grow, so at most 64 MiB of chunk data is held. 64 rather than §3.4's 100 MiB keeps the 1 GB transfer's memory near the measured 41–43 MB plus the larger chunks; the `large` benchmark should be re-run to confirm.
  - **Low battery:** on battery at 20 % or less, or in macOS Low Power Mode, runs wait and their triggers pile up; "Sync now" still runs; when power is back everything waiting syncs at once. The folder says "Waiting to sync: the battery is low". Read from `pmset` on macOS and `/sys/class/power_supply` on Linux, once a minute with the wake and network check.
  - **HTTP-level `nc-api` tests** against a mock server (`wiremock`): 401 (not retried, password not shown), 423 (retried until free), 429 and 503 with `Retry-After` in seconds and as a date, maintenance mode (not retried), 507, 412, a 200 instead of a 207 (a captive portal), and an 8 MB error body.
  - Fixed after a review: names are measured in UTF-16 units on macOS (APFS allows 255 of them; the byte limit is Linux's), and the "not synced" list keeps what a targeted run didn't look at.
- Not done:
  - **The comparison with the official client:** the commands are in BENCHMARKS.md, to be run on this machine.
  - **Re-measuring idle memory and per-run cost at 100k files** after the cheaper runs (`bench -- startup` and `bench -- idle` against the Docker server). Expected from the per-file numbers: a startup peak of about 40–50 MB instead of 240 MB, and a few milliseconds of CPU for a server check instead of 2.4 s. If idle memory is still over 30 MB, what a full run holds per file is now the journal's items (about 280 B) and the local scan (about 140 B); comparing them as a sorted merge while reading would avoid holding both.
  - **Dogfooding** on a real account (skipped for now).
  - Metered networks, and power on Windows, aren't detected yet (NWPathMonitor, the Windows power and network cost APIs, NetworkManager). Polling doesn't slow down on battery yet (§3.1).
  - NFD names for new local children on file systems that don't normalize (Linux): kept by name, not yet tested end to end.
  - Seen once: the Docker test `interrupted_at_any_call_the_next_runs_finish_the_job` failed with a run that kept recording `edit.txt` and didn't settle; it passed on the next try. Not yet explained.
  - From earlier phases, still open: native wake and network notifications, FSEvents replay since the last event id, bulk file ids on Windows, a 24-hour soak, adopting 50k files against a real server.

### Phase 10: Packaging and release (≈1.5 weeks)
1. **macOS:** universal binary (arm64 + x86_64), Developer ID signing, notarization, DMG.
2. **Windows:** NSIS or MSI installer and code signing (for example Azure Trusted Signing).
3. **Linux:** AppImage, `.deb` and `.rpm`. Document that GNOME needs the AppIndicator extension to show the tray icon, and that GPUI needs Vulkan, which can be missing in VMs or on old GPUs.
4. **Bundling and updates:** `cargo-packager` builds all installers, and its updater installs signed updates from GitHub Releases.
5. User docs: install, migrating from the official client, troubleshooting.
6. **Public beta.**

**Status (2026-12-14): installers, updates, the release workflow and the user docs are in place, and the repository is public on GitHub, where CI builds and tests macOS, Windows and Linux on every push. No release has been made, nothing is signed, and the release workflow hasn't run yet (it runs on a `v*` tag).**
- **Packaging:** cargo-packager 0.11.8, configured in `apps/desktop/Cargo.toml`; `scripts/package.sh` builds this platform's installers into `target/packages/`.
  - macOS: a universal `.app` (`LSUIElement`, macOS 11+, hardened runtime) and `.dmg`, ad-hoc signed. Built and checked locally (see below).
  - Windows: an NSIS installer for the current user (no admin).
  - Linux: an AppImage and a `.deb` (package `bettersync`, depending on Vulkan, Wayland, X11 and font libraries).
  - **No `.rpm`:** cargo-packager can't make one; the AppImage covers RPM distributions for the beta.
- **Signing, switchable without code changes:** `APPLE_SIGNING_IDENTITY` (with the certificate and notarization variables cargo-packager reads) and `WINDOWS_SIGN_COMMAND` (for example Azure Trusted Signing). Neither has been used yet (Q3).
- **Updates** (`apps/desktop/src/update.rs`, cargo-packager-updater): `latest.json` from the latest GitHub release, checked a minute after start and daily, and from the tray menu. Signed with minisign; the public key is `apps/desktop/updater-key.pub`, which is empty until the key is generated (updates are off until then). Installing replaces the app (only an installed one: never a bare build, whose folder the updater would replace), quits, and starts the new one once the old process has exited. Updates the macOS app, the Windows installer and the AppImage; not the `.deb`. Not tried end to end yet: that needs a published release in a public repository.
- **Release workflow** (`.github/workflows/release.yml`): on a `v*` tag, checks the version, builds the three platforms, writes `latest.json` (`scripts/latest_json.py`) and creates a draft release.
- **Docs:** [INSTALL.md](INSTALL.md) (including opening unsigned builds and the GNOME and Vulkan notes), [MIGRATING.md](MIGRATING.md), [TROUBLESHOOTING.md](TROUBLESHOOTING.md), and [RELEASING.md](RELEASING.md) for the maintainer.
- Fixed along the way: "Start at login" from an AppImage pointed at its temporary mount; it now uses the AppImage's path.
- **A full review (2026-12-14)** of every crate and app found 27 bugs, all fixed with a regression test each: ignored files lost when their folder was deleted on the other side, a symlinked folder followed by a targeted scan, unsafe server names on Windows, bulk upload replacing a newer server file, adopted virtual files never downloaded, runner retries and lost confirmations, and CLI commands skipping their checks. ARCHITECTURE.md and RECONCILER.md describe the fixed behaviour.
- **Quality of life (2026-12-14):** a folder's first sync ignores the new-folder size limit; large folders that wait are announced and downloaded with one button (popover, settings, folder tree, notification); windows close from their own buttons and ⌘W again; Pause for 1 hour; setup ends by offering start at login; banners and messages wrap and scroll instead of running out of their windows.
- **Still to do before the public beta:**
  - Generate the update key (RELEASING.md) and add the secrets.
  - Tag a first version so the release workflow runs, and fix what fails in it.
  - Try each installer on a clean machine, and an update from one release to the next.
  - The Phase 9 leftovers: the comparison with the official client, re-measuring at 100k files, dogfooding.
  - Publish the first release.

### After v1 (roughly in priority order)
1. Multi-account UI (the data model already supports it).
2. Windows virtual files through the Cloud Files API (`cfapi`, through `windows` or `cloud-filter`).
3. macOS virtual files through a File Provider extension in Swift, bridged to the engine with UniFFI. This requires moving the engine into a separate daemon or XPC service.
4. Finder Sync badges and context menus, and Explorer overlay icons and context menu: share link, open in browser, versions.
5. FSEvents replay since the last event ID, and the NTFS USN journal, for near-instant startup.
6. Linux: Flatpak, then maybe FUSE-based on-demand files.
7. E2EE folders.

**Total to public beta: roughly 5 months** part-time (sum of the phase estimates, about 20 weeks, before slippage). Phases 3–4 are the riskiest and most important, so it's best not to rush them.

---

## 6. Testing strategy

| Layer | How |
|---|---|
| `nc-api` | `wiremock` unit tests for parsing and edge cases, plus integration tests against the docker Nextcloud |
| Reconciler | Table-driven tests (one per decision-table cell), `insta` snapshots of plans, `proptest` convergence and no-loss properties |
| Executor | `testkit` fakes for deterministic failures, plus real server and temp dir, plus a fault-injecting proxy |
| End to end | Scripted scenarios with two "devices" (two engine instances on two dirs, same account) to test real multi-device behaviour |
| Soak | 24 h random-edit runs in CI, nightly |
| Benchmarks | Fixed datasets (100k small files, deep tree, 10 GB file), results tracked over time |

---

## 7. Conflict policy: "ask before syncing"

A conflicted path goes into the `conflicts` table and is **paused**. The local file is left exactly as it is. The rest of the folder keeps syncing. Where a server version exists, it is downloaded into a staging area (`<data_dir>/conflicts/<id>/`), so the user can open both versions before deciding.

| Local | Remote | Default behaviour |
|---|---|---|
| Modified | Modified, **same content** | Not a conflict. Only the journal is updated |
| Modified | Modified, different content | **Ask:** Keep mine (upload with `If-Match`), Keep server (local copy goes to the trash), or Keep both (local renamed to `name (conflict <device> <date>).ext` and uploaded) |
| Created | Created at the same path, different content | **Ask**, same choices |
| Modified | Deleted | **Ask:** Re-upload mine, or Delete (local copy goes to the trash) |
| Deleted | Modified | **Ask:** Restore the server version, or Delete it on the server too (it goes to the server's trash bin). *(Decided, Q1)* |
| File | Became a directory, or the other way round | **Ask** |
| Renamed to A | Renamed to B | **Ask:** Keep the local name or the server name. *(Decided, Q2)* |
| Edited | Renamed | Not a conflict: apply both (rename, then upload) |
| Edited inside a folder | Folder deleted | **Ask** for the edited files. The folder is kept until that is resolved |

Notifications: one OS notification per sync run that produced conflicts (not one per file), and a persistent badge on the tray icon.

---

## 8. Open questions

- ~~Q1~~ **Decided (2026-12-07):** "deleted locally, modified on the server" asks, like the other conflicts.
- ~~Q2~~ **Decided (2026-12-07):** "renamed differently on both sides" asks which name to keep.
- **Q3:** For distribution, do you have, or plan to get, an Apple Developer account (needed for signing and notarization) and a Windows code-signing certificate? Without them users get Gatekeeper and SmartScreen warnings. *Status (2026-12-07):* not yet. The beta ships ad-hoc signed on macOS and unsigned on Windows; both can be switched on later without code changes (RELEASING.md).
- ~~Q4~~ **Decided (2026-12-07):** GitHub, `KingProNoob2/bettersync`, private until the public beta. Updates only work once it's public.
- **Q5:** Should the project name and bundle identifier stay `BetterSync` / `…bettersync`? The name should not suggest it's an official Nextcloud product.
- **Q6:** Should telemetry stay off entirely? (Proposed: none at all; debug bundles are exported only manually.)
- ~~Q7 (dev environment)~~ **Decided:** the project stays in `~/Nextcloud/Projects/BetterSync`. The build directory `target` is added to the official client's ignore list through its settings UI (Settings → General → Edit Ignored Files), because its config can't be edited from outside its sandbox. The repo's `.gitignore` lists them as well. *Status (2026-12-06):* the official client isn't running (it crashed and wasn't restarted). So nothing syncs this folder for now, and the patterns are only needed if it's started again. While it's off, the code is backed up only by a git remote (see Q4). When dogfooding BetterSync on `~/Nextcloud`, add `target/` to BetterSync's own ignore list. Adopting this folder will also be a real-world test: the official journal is stale, and local changes made since then were never uploaded.
