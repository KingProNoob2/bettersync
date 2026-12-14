# Architecture

This document describes how the code is organised and the rules that keep it that way. For the sync algorithm, data model and roadmap, see [PLAN.md](PLAN.md).

## Process model

BetterSync v1 is **one process**, all Rust. The desktop app (GPUI) hosts the sync engine and talks to it only through an `EngineHandle`, an async, channel-based API plus a stream of events. Windows are created when the user opens them and removed when they're closed, so most of the time only the engine and the tray icon are running.

The `bsync` CLI links the same engine. Every feature works from the CLI before the UI uses it.

Because the UI depends only on `EngineHandle`, the engine can later move into a separate daemon. That will be needed for the macOS File Provider extension.

## Crates and allowed dependencies

```
apps/desktop ──┐
               ├──► engine ──► journal ──► sync-path
apps/cli ──────┘      │   ├──► nc-api
                      │   └──► sync-path
                      └──► platform
testkit ──► engine, nc-api, sync-path (in-memory fakes; dev-dependency only)
```

| Crate | Responsibility | Must not |
|---|---|---|
| `nc-api` | Speak the Nextcloud protocol: Login Flow v2, OCS, WebDAV, chunked and bulk upload, notify_push | Know about sync, journals or local files |
| `sync-path` | The `SyncPath` type: relative, validated, NFC paths shared by every layer | Touch the file system |
| `journal` | SQLite schema, migrations, typed queries for one sync folder | Do network I/O or make sync decisions |
| `engine` | Discovery, reconciler, executor, watchers, scheduler, `EngineHandle` | Depend on GPUI or any UI |
| `platform` | OS specifics behind small APIs: directories, logging, keychain, trash, FS probes, power and network events | Contain sync logic |
| `testkit` | In-memory file system, server and journal, a model executor for reconciler tests, and `Remote` fakes with fault injection for executor tests | Be a normal dependency (dev-dependency only) |
| `apps/*` | Wiring, argument parsing, presentation | Contain sync logic |

### Engine internals

```
LocalWatcher ─┐
RemoteWatcher ┼─► Scheduler ─► Discovery ─► Reconciler ─► Executor
              ┘   (debounce)   (snapshots)   (pure plan)   (I/O, journal updates)
```

- **The reconciler is pure.** `(base, local, remote) -> Plan`, with no I/O, no clock and no randomness. That's what allows exhaustive table tests and property-based tests.
- **The executor is the only code that changes files or the server.** The exceptions are local only: leaving a folder out of the sync moves its local copy to the trash (`engine::selective::exclude`), after the sync has stopped seeing it, and resolving a conflict may trash or rename the local item (`engine::conflicts::resolve`). Each completed op updates the journal in its own transaction, so a crash never loses progress.
- **Server access goes through the `Remote` trait** (`engine::remote`): `DavRemote` over `nc-api` for real, `testkit::MemRemote` in memory, and `testkit::Faulty` around either one to inject faults. The local disk is used directly; tests use temporary folders.

## Paths (`sync-path`)

- **`SyncPath`** is how the engine names an item: relative to the sync root, `/`-separated, no leading or trailing slash, `""` for the root. Every segment is checked (no empty, `.`/`..` or control characters) and normalized to NFC, the form the server and macOS use.
- **Ordering is byte order**, which is what SQLite's `BINARY` collation uses. A sorted list of paths and a journal range query therefore agree, and a subtree is the range `[dir/, dir0)`, since `0` is the byte after `/`.
- **Local names that aren't NFC** (common on Linux, where file systems don't normalize) are kept beside the `SyncPath` (`LocalEntry::local_rel`), so the file can be found again under its real name.
- **Names that can't be created** are reported by the reconciler as problems (listed as "not synced", never retried, never deleted):
  - `name_too_long`: over 255 UTF-16 units on macOS and Windows, or 255 bytes on Linux. A server name can fit the server and not the disk (100 CJK characters are 300 bytes, too long for ext4).
  - `portable_name_problem`: what Windows can't store (reserved characters, reserved device names including `COM¹`–`³`, `LPT¹`–`³`, `CONIN$` and `CONOUT$`, a trailing dot or space). Checked for downloads on Windows.
  - `ServerNames`: what the server refuses, from its capabilities (`files.forbidden_filename*`, Nextcloud 30+). Checked for uploads. The server answers some of these with a 500, which would otherwise look transient and be retried for ever.
- **Case clashes** compare `case_fold` keys: lowercase, plus `ς` folded to `σ`, which lowercasing keeps apart but APFS and NTFS don't.

## Journal

One SQLite database per sync folder, in the data directory (`journal` crate).

- **Schema** is versioned with `PRAGMA user_version`. Migrations run in order when a journal is opened. A journal from a newer BetterSync is refused rather than misread. Tables: `items` (path, kind, the local state, the remote state and the checksum from when both sides last agreed), `uploads` (chunked uploads to resume) and `meta`. Migration 2 adds `pending_downloads` (downloads about to be put in place, for crash recovery) and `errors` (per-path failures and when to retry). Migration 3 adds `selective` (selective-sync choices, see below), and migration 4 adds `conflicts` (see [Conflicts](#conflicts)). Activity gets its own table with the desktop app.
- **One writer thread.** All writes go through `Journal::write(ops)`, which queues a batch and returns a ticket that can be awaited or waited for. The thread commits queued batches together in one transaction, and if that fails it replays them one by one, so a bad batch never takes good ones down with it. Reads use their own connection (WAL mode) and never wait for the writer. Write transactions (and the migration, which reads the schema version inside its transaction) are `IMMEDIATE`: when another process (`bsync`) writes at the same time, they wait for it (10 s at most) instead of failing.
- `items` is a `WITHOUT ROWID` table keyed by path, with partial indexes on `(device, inode)` and `file_id` for move detection. 64-bit unsigned values (inodes, sizes) are stored as their `i64` bit pattern.
- Measured on an M-series Mac: 100k items written in one batch in about 0.3 s and read back in about 40 ms.

## Local layer

- **Scanner** (`engine::local::scan`): walks a sync folder, or one directory in it, on a pool of threads (one task per directory, `rayon::scope`). It records path, kind, size, mtime (ns), and device and inode. It never follows symlinks. Symlinks, special files, invalid names, names that clash after NFC normalization, and unreadable directories become `Problem`s, not entries. An unreadable directory's contents are *unknown*, never "deleted". A missing or unreadable start directory is an error, never an empty snapshot. Entries come back sorted by path. 100k files in 1,000 folders take about 0.1 s on an M-series Mac.
- **Ignore rules** (`engine::ignore`): the official client's `sync-exclude.lst` format (spaces around a pattern don't count, `]` deletable, trailing `/` for directories only, `/` in a pattern to match the path, otherwise the name at any depth). They're compiled once into two `globset`s, one for names and one for paths. Built-in defaults cover OS metadata, office and editor temp files, partial downloads, the state files of sync clients (including the official client's journal), and build output and tool caches with names of their own (`.build`, `.gradle`, `.kotlin`, `.cxx`, `.externalNativeBuild`, all deletable). Matching ignores case on macOS and Windows. The scanner checks the raw name before building a `SyncPath` and doesn't enter ignored directories.
- **Build output** (`engine::build_output`): `target` and `build` are ordinary names, so no pattern can skip them. They count as build output only next to their tool's file: `target` next to a `Cargo.toml` or holding Cargo's `CACHEDIR.TAG`, `build` next to a `build.gradle(.kts)` or `settings.gradle(.kts)`. The scanner tells them by the names it listed (and a read of the tag), skips them as deletable ignored folders and reports them; a scan that starts inside one finds nothing. The watcher drops events inside one, so a build doesn't start runs. Each run hides them on every side (`reconcile::Options::build_output`): those the scanner skipped, plus every candidate folder with its marker next to it on any side (base, local or server). One side alone would make the folder look deleted there and deleted on the other. A synced folder that becomes build output is left as it is on both sides; being deletable, it never keeps a deleted project folder. How build output is told is part of the rules' fingerprint.
- **Hasher** (`engine::hash`): SHA-1 on a small thread pool, returning a future. Size, mtime and inode are compared before and after, and a file that changed while it was read is reported as `Changed`, not given a checksum. The result is the `SHA1:<hex>` form that Nextcloud stores.
- **Platform** (`platform::fs`): `file_identity` (inode on Unix; the volume serial and file index on Windows, through `file-id`), `is_case_sensitive(dir)` (creates and looks up a probe file named `.~bsync-case-probe-…`, which the built-in rules ignore) and `move_to_trash` (`NSFileManager` on macOS, so there's no Finder automation prompt; the Recycle Bin on Windows; the freedesktop trash on Linux).
- `bsync scan <dir> [--list] [--hash] [--exclude FILE]` runs all of this on a folder and prints counts, problems and timings.

## Reconciler

`engine::reconcile` decides what a sync run does: `reconcile(input, options) -> Plan`. It is pure, with no I/O, no clock and no randomness. The full description and the decision table are in [RECONCILER.md](RECONCILER.md). In short:

- **Files:** `mod.rs` (types and entry points), `build.rs` (matching items to nodes, placement, move cycles), `decide.rs` (deletions, clashes, permissions, content, conflicts), `schedule.rs` (ordering against simulated trees, dependencies, swaps, folder ETags).
- **Identity:** local items match the journal by `(device, inode)`, remote items by `oc:fileid`, then by path. That's how moves are found and executed as moves.
- **Nothing is deleted unless nothing changed on the other side**, checked recursively through folders. Anything else is a conflict, and conflicts are left exactly as they are.
- **The plan is executable as given.** Every op's paths are where things are when it runs, every op lists the ops it depends on, and swaps go through a temporary name. `testkit::World` applies plans with strict checks to prove it.
- **Two passes with checksums.** `hash_candidates()` lists the local files whose checksum could change the plan. The engine hashes only those, then reconciles again.
- **Tests:** a named test per decision-table cell (`engine/tests/decision_table.rs`) and proptest properties over random histories (`engine/tests/convergence.rs`).

## Discovery

`engine::discovery::discover` builds the remote snapshot for the reconciler. It lists the scope folder, then every folder below it, up to 8 listings at a time. A folder whose ETag and file id match the journal is not listed: its subtree is as in the journal, so a sync where nothing changed lists only the root. Such folders are only named (`RemoteSnapshot::unchanged`); their contents aren't copied out of the journal (see trimming below). Two exceptions list unchanged folders after all, because the journal has no rows for what the ignore rules hide in them: a synced folder missing from the local scan (maybe deleted here) is listed with everything in it before the reconciler decides whether to delete it on the server (`discovery::list_unchanged`), and when the ignore rules changed (their fingerprint, `IgnoreRules::fingerprint`, is kept in the journal's `meta` table) the run forgets every folder ETag in the journal and lists and scans everything. A listing that fails makes that folder *unknown*, and the reconciler then deletes nothing in it. An entry that can't be synced (no file id, a name that isn't valid NFC, a path outside the folder) makes only its own place unknown, and is listed with the reason (`Listing::unusable`).

## Executor

`engine::exec::Executor` carries out a plan. It is the only code that changes files or the server.

- **Scheduling:** an op starts when the ops it depends on are done. Journal-only ops run at once, server and disk metadata ops 4 at a time, transfers 6 at a time. An op whose dependency failed is skipped, and the run reports why.
- **One journal commit per op**, so a crash loses at most the op in flight. Every op changes the disk or the server first and records it after, so a crash in between leaves a change the journal doesn't know about yet, which the next run sees and finishes (a move it finds made on both sides, a delete on both, an upload whose server copy already has the checksum). Before anything else, every run (except a dry run) calls `exec::recover`, which deals with what a crashed run left behind. The tests kill runs at every server call, and lose every journal write after the first *k* of a run, at every *k* (journal feature `faults`).
- **Quitting:** the app cancels every folder and waits briefly (`EngineHandle::stop`, within GPUI's 200 ms for quit hooks) for the runs to end and their journals to close. A run ended that way has recorded what it did and removed its partial downloads. One that doesn't end in time is cut off like a crash. `bsync sync` and `bsync daemon` stop on Ctrl+C or `SIGTERM` by cancelling the run and waiting for it to end.
- **Downloads** go to a temporary `.~bsync-<hex>.part` file next to the target. The checksum is verified and the server mtime set. The local file is checked again just before the rename: a local edit is never overwritten. The rename and the journal record happen in one blocking step: the pending download is written to the journal first (`pending_downloads`), so `recover` can record a download that was renamed, or remove a temporary file that wasn't. A download that fails or is stopped half way removes its temporary file. One left by a crash before that point is removed by a later run that scans its folder, once it is an hour old. A file that is replaced keeps its permission bits (Unix; not its extended attributes). New items go into a folder under its name on disk, which may not be NFC (Linux), and `recover` and conflict resolution look names up that way too.
- **Uploads:** an edit is sent with `If-Match`, and a new file with "create only". The local file is read and checked to be unchanged, its size and mtime both before and after. New files up to 1 MiB in a folder the same run created go through bulk upload, 100 per request and at most 2 requests at a time: parallel bulk requests into the same folders contend for the same database rows when the server updates folder ETags. Bulk upload replaces a file it finds, so it is used only where none can be: in a folder that didn't exist when the run made it. A new file anywhere else may have been created on the server since the listing, which only a create-only `PUT` notices. Files above 10 MiB are uploaded in chunks and resume from the chunks the server already has (`uploads` table). Chunks start at 10 MiB. Each new upload sizes them from the rate measured on earlier whole chunks (`ExecOptions::chunk_rate`, shared across runs): what takes about 10 s at that rate, up to 64 MiB. A session keeps its size, so resuming isn't affected. Chunk data is read into memory, so larger chunks are sent fewer at a time: 3 of 10 MiB, 2 of 32 MiB, 1 from 64 MiB (`chunk_memory`, 64 MiB). Every chunk is read in order and hashed as read, the chunks the server has already too. If that hash isn't the checksum computed before the upload (the file changed in place without a new size or mtime), the session is thrown away and the upload counts as changed.
- **Too large (413):** a proxy in front of the server may limit request bodies. A refused chunk throws the session away, a resumed one too, and the upload starts again with chunks half as large, down to 1 MiB (or the configured chunk size, if smaller). A single `PUT` that is refused is sent in chunks instead. A refused bulk request is split in two, down to single `PUT`s. The limit learned (half the refused size) is kept with the chunk rate, so later chunks and bulk batches stay under it. A bulk answer that can't be read doesn't stop the run: its files are sent singly, and those that did arrive fail their create-only `PUT` and are compared by the next run.
- **Locked files (423):** transient, so retried with backoff. The executor then asks who holds the lock (`Remote::lock_holder`, a PROPFIND of the files_lock properties) and says so in the error: "/report.docx is open in Nextcloud Office by Ann on the server". A bulk-upload file refused as locked counts as transient too.
- **Lost answers:** when an upload fails, the server copy is checked; if it already has the right checksum, the upload counts as done. A delete that finds nothing (404) counts as done. A move retried after a lost answer fails (Nextcloud answers 412, as the target exists); it counts as done if the source is gone and the target is there with the journal's file id. A new folder whose `MKCOL` fails with 405 counts as done if a folder is there. When a write's answer lacks the ETag, the ETag is read back with a PROPFIND, but only kept if the server's checksum is ours: otherwise it's recorded as unknown, so the next run compares instead of taking someone else's version as ours. Nextcloud keeps no checksum for bulk uploads, or for uploads from the browser. So the next run downloads and hashes the server copy of a file that is new on both sides, has the same size and has no server checksum, and records it instead of reporting a conflict. If they differ and the conflict's server version is staged, later runs hash the staged copy while the server's ETag and size are still those of the staged version, instead of downloading it again.
- **Deletes:** local deletes go to the system trash. A server folder is deleted only if its ETag still matches the plan's. Nextcloud rejects `If-Match` on folders, so the executor checks the ETag itself. When the ETag isn't known (the plan changed something inside the folder), it lists the folder tree and compares it with the journal.
- **Moves** never replace an existing target: `platform::rename_noreplace` locally, and `Overwrite: F` on the server.
- **Errors** are classified as:
  - `Changed`: a guard failed, so the next run will see why. Not an error.
  - `Transient`: retried inside the op with backoff.
  - `Item`: only this path fails.
  - `QuotaFull` (507) and `DiskFull` (`ENOSPC`, `EDQUOT`): the server's storage or the local disk is full. The rest of the run goes ahead, but uploads (or downloads) at least as large as the smallest that didn't fit fail at once instead of being sent. Smaller ones might still fit.
  - `Auth` or `Fatal`: both stop the run. Maintenance mode (a 503 with Nextcloud's `ServerMaintenanceMode`) is `Fatal`: it isn't retried inside the op, and the runner tries again later with a growing delay.

  A path that keeps failing waits before its next attempt (`errors` table): 10 s for transient errors (a lock, a 5xx, the network) and 1 minute for the others, doubling up to 6 hours, or 30 minutes for a full disk or server, since space is often freed soon.
- **Without a trash** (the system trash refused, for example on a network volume), a file the server deleted is deleted outright, and a folder only if it's empty. A folder with contents is left in place and reported.

## One sync run

`engine::sync::sync_once` is one run of a folder:
1. `recover`.
2. Scan and discover.
3. Trim (`reconcile::trim`): leave out the contents of folders that are settled on every side, and fill in from the journal what is known to be as in it (unchanged server folders, and the unscanned rest of a targeted run) only where it isn't left out.
4. Hash the candidate files.
5. Reconcile.
6. Compare checksum-less files created on both sides.
7. Stop if a guard tripped (unless the user confirmed) or if it's a dry run.
8. Execute, and record errors.

- **Full or targeted.** A run always reconciles the whole folder. A *full* run scans all of it. A *targeted* run (`LocalScope::Dirs`) scans only the folders the watcher reported, plus the folders whose contents changed on the server (the parents of new, changed, moved and deleted server items). Everything else comes from the journal as it was last synced. Keeping the whole folder in scope means moves between folders and the safety guards still work. What can't change the plan isn't loaded or reconciled, though: a targeted run reads no journal rows inside server folders that are unchanged and not scanned, and trimming leaves out every settled folder's contents, so a run that only checks the server holds a few hundred items, not the whole folder. The executor's guards check the real files before changing anything, so a local change nobody reported is never overwritten: it waits for the next full run.
- **Settling:** a file modified less than `min_age` ago (2 s in continuous sync) isn't uploaded yet, since it may still be being written. The report lists it, and the runner comes back for it.
- `bsync sync LOCAL REMOTE` runs one full run with a progress line. Ctrl-C cancels cleanly, and when a guard trips the CLI asks before running again. On a first sync, a missing local or server folder is created (a dry run only says so). Like the app, it refuses folders `engine::local_folder::check` refuses (checked against the app's folders and BetterSync's own directories).

## Continuous sync

`engine::runner::FolderRunner` keeps one folder in sync. It runs until cancelled and turns `Trigger`s into runs.

- **Triggers:**
  - `engine::watch::LocalWatcher` (the `notify` crate: FSEvents, inotify, ReadDirectoryChangesW) sends the parent folder of every changed path. Paths the ignore rules skip send nothing, and BetterSync's own temporary files are among them. A watcher that lost events asks for a full scan.
  - `engine::watch::PushWatcher` turns notify_push events into "the server changed". When notify_push refuses the login, it says so (`Trigger::PushRefused`): the runner polls instead and checks the login with the server at once, and the app shows a warning.
- **Debounce:** a run starts once triggers have been quiet for 1 s, or 10 s after the first one at the latest. One run at a time; triggers that arrive during a run wait for the next one.
- **Full runs** happen at startup, when the watcher lost events, after a wake or a network change, and every 6 hours.
- **Without notify_push**, or while it's disconnected, the runner checks the server folder's ETag every 30 s. The check runs alongside everything else, so a server that doesn't answer holds up no run and no cancelling; one without an answer in 30 s is dropped.
- **Without a file system watcher** (it couldn't start, say at Linux's inotify limit), the whole folder is scanned every 5 minutes (`RunnerOptions::scan_without_watcher`), and the folder's status says so (`FolderStatus::warning`).
- **Follow-ups:** files that were too new to upload, ops that found something changed, and paths waiting for an error backoff each get another run when they're due. A path whose backoff is over but whose op the run held back (a file still being written) or skipped comes back with what held it, not in a run of its own at once, so runs never follow each other back to back. A run that couldn't start (the server unreachable, in maintenance) or that stopped is retried after 15 s, doubling up to 10 minutes, and reported as `RunnerEvent::Failed` so the UI says "retrying", not "up to date". The retry keeps what the user asked for: a confirmed safety check, "Retry now", running while held for power.
- **A run a safety guard stopped** keeps the folders it was to scan; they go along with the next run there's a reason for, so local changes made while the guard stands aren't left for the next full run when the guard goes away without a confirmation.
- **A rejected login ends the runner** (`RunEnd::NeedsLogin`): a 401 in a run, in discovery or in the poll. Retrying a revoked app password would only fill the server's log.
- **Wake and network changes** (`platform::SystemWatch`) are noticed once a minute by comparing snapshots. The wall clock moving much further than the monotonic clock means the computer slept. A change in the set of IP addresses means the network changed. Native notifications (NSWorkspace and NWPathMonitor, Windows power and network events, logind and NetworkManager) can replace this later.
- **Power** (`platform::power`, asked with the same once-a-minute check through `RunnerOptions::power`): on battery at 20 % or less, or in macOS Low Power Mode, runs are held back and their triggers collected (`RunnerEvent::Held`, `SyncState::Held`, "Waiting to sync: the battery is low"). "Sync now" still runs. When power is back (`RunnerEvent::Resumed`), what waited syncs at once. macOS reads `pmset`, Linux `/sys/class/power_supply`; Windows and metered networks aren't detected yet.
- **Idle,** the runner wakes only for that once-a-minute check and, without notify_push, the 30 s poll. Measured on `bsync daemon`: 0.01 s of CPU in 50 s.
- `bsync daemon LOCAL REMOTE` runs one folder in the foreground and prints a line for every run that changed something. The desktop app runs every configured folder through `EngineHandle` (see [Engine handle](#engine-handle)).

## Selective sync

`engine::selective`. The choices are in the folder's journal (`selective` table: path, state, size), not in `config.toml`, so a choice and the change it makes to the base commit in one transaction.

- **Excluded:** the user left a server folder out. Discovery doesn't list it, and the reconciler doesn't see it on any side (base, local, remote). Whatever is in a local copy stays as it is, unsynced.
- **Excluding** (`exclude`) first forgets the folder in the journal and records it as excluded, then moves the local copy to the trash (or keeps it, if the user says so). In that order: a crash in between leaves an excluded folder with its local copy. The other order could leave a forgotten-but-not-excluded folder with no local copy, which the next sync would delete on the server. `check_exclude` lists the files in the local copy that aren't synced (new, or changed since the last sync, and ignored items not marked deletable with `]`, which are never on the server), so the user can decide before anything is lost. The CLI refuses to trash such a copy without `--keep-local` or `--trash-local`. The app keeps it, names the first of those files, and offers to show the copy or move it to the trash anyway.
- **Including** (`include`) drops the folder's rows (a kept local copy is then matched against the server like a new folder on both sides: equal files are recorded, not conflicted), marks it *approved*, and clears the ETags of the folders above it in the journal. Without that, discovery would skip those folders as unchanged and never get down to the included one.
- **New large folders:** a run that finds a folder new on the server (no base row, not moved from a synced place by file id, not on this computer) and larger than `new_folder_limit` (500 MB by default; `oc:size` includes everything inside) records it as *undecided*. Undecided folders are left out like excluded ones until the user includes or excludes them. Only the topmost new folder counts. *Approved* entries stop the check for a folder the user let in, and are dropped once it has been synced.
- **Not on the first sync:** the user has just chosen what syncs (in the setup's folder tree, or by excluding before the first run), so a folder's first sync downloads every folder they didn't exclude, however large. A first sync is one with nothing in the journal yet, or one whose journal holds `first_sync` in `meta` (`sync::FIRST_SYNC_META`, set by `add_folder`). That key is removed only after a run that covered the whole folder and wasn't stopped or cancelled, so a first sync that is interrupted halfway still isn't held up by the limit when it goes on.
- **Downloading what waits:** `EngineHandle::include_waiting` includes every undecided folder of a sync folder at once (under the folder's lock, like `include`) and starts a full run. A run that finds new large folders sends `EngineEvent::NewLargeFolders` with their paths and sizes, for a notification.
- **Browsing:** `subfolders(remote, journal, dir)` lists one server folder (one `PROPFIND`) with sizes and states (synced, partly, excluded, undecided), for a tree that expands lazily.
- CLI: `bsync folders`, `bsync exclude`, `bsync include`; `--new-folder-limit MB` on `sync` and `daemon`. A running daemon reads the choices at the start of each run.

## Adoption

Taking over a folder that already has the files, without transferring them (`engine::adopt`).

- **From the official client's journal** (`.sync_*.db` in the folder, read read-only by `journal::official`): every `metadata` row becomes a base row. The remote state is copied: `oc:id` is turned back into `oc:fileid`, an ETag of `_invalid_` becomes empty (listed again), and a SHA-1 checksum is kept. For the local state, each file is stat'ed. If its size and modification time (to the second) are as recorded, its current identity goes in, and the first sync neither hashes nor transfers it. If they aren't, the recorded state goes in, so the first sync sees a local change (and hashes the file to tell an edit from a touch). Virtual-file placeholders are left out, and so are rows whose folder isn't there (the base is a tree). The selective-sync lists (`selectivesync`: blacklist, whitelist, undecided) are taken over. `match_server` then compares the top of the server folder with the import: a journal from another server or folder shares no file ids, and the CLI undoes the import.
- **Without one:** syncs run with `SyncOptions::adopt` until one gets through the whole folder (a full run that didn't stop). The app and `bsync adopt` keep a mark in the folder's journal (`meta` key `adopt`) until then, so quitting, pausing or logging in again before that doesn't lose it; `bsync sync`, `daemon`, `resolve` and a second `bsync adopt` go on with it. `SyncOptions::adopt` sets the reconciler's `trust_size_and_mtime`. A file on both sides is the same when the checksums agree, or, where the server has none, when size and modification time agree. Those files aren't even hashed. Anything else is an ordinary change or conflict (a same-size file with another modification time is downloaded and compared).
- **The official client must be quit** (`platform::official_client_running` looks at the process list), and the folder removed from it afterwards: two clients on one folder undo each other's work.
- **Its config** (`nextcloud.cfg`, a Qt INI file) is read by `engine::official_config` for accounts and folder pairs. On macOS, current builds keep it in their sandbox container, which other apps can't read without the user's consent; `bsync official` says so and takes `--config`.
- Measured: 50,000 files in memory: import 0.14 s, first sync 0.7 s, nothing transferred or hashed. A real official journal (117k items) imports in 1.1 s.
- CLI: `bsync adopt LOCAL REMOTE [--journal FILE | --no-journal] [--dry-run]`, `bsync official [--config FILE]`. `adopt` never creates the server folder: a missing one (a mistyped path) is an error, and an imported journal is undone when the server folder is empty, since every file would look deleted there.

## Conflicts

`engine::conflicts`, "ask" mode (PLAN §7). A conflicted item is paused: the reconciler leaves it as it is on both sides, and the rest of the folder keeps syncing.

- **Recorded** after every run that isn't a dry run, in the journal's `conflicts` table: path, kind, each side's kind, size, modification time and ETag, when it was found, and where the server's version is staged. A conflict that comes up again keeps its `found_at`. A conflict that went away (resolved, or fixed by hand) is removed, along with its staged copy.
- **Staged:** with `SyncOptions::conflict_stage` set, the server's version of a conflicted file (up to 1 GiB) is downloaded to `<stage>/<id>/<name>`, so the user can compare the two versions. It's downloaded again only when the server's ETag changes. Each run that stages also deletes staging folders of conflicts that are gone, and a folder is emptied before a new download into it, so a copy that a killed run hadn't recorded yet doesn't stay behind. The CLI stages under `<data>/conflicts/<journal name>/`.
- **Resolved** by `resolve(folder, remote, opts, path, choice)`. It looks at the current state first (a dry run), so the choice applies to what is there now. It changes no file on the server: it edits the base, and at most moves the local item to the trash (after checking it is unchanged) or renames it with `rename_noreplace`. The next ordinary run then sees a one-sided change and carries it out with all the executor's checks. To make that work, a base row may lack one side's state, which means "not on that side yet": the run creates the item there instead of reading the absence as a deletion.

| Conflict | Keep mine | Keep the server's | Keep both |
|---|---|---|---|
| both edited, both created | the server's state becomes the base: mine uploads with `If-Match` | mine to the trash, base dropped: theirs downloads | mine renamed to a conflict copy, base dropped: both sync |
| edited here, deleted on the server | the base forgets the server side (and of deleted folders above): mine uploads | mine to the trash | mine renamed and uploaded |
| deleted here, changed on the server | the base says it's gone here, for everything on the server now: deleted on the server (trash bin) | the base forgets the local side (and of deleted folders above): downloads | refused |
| my folder, their file | the server file is deleted (`If-Match`) and my folder uploaded | mine to the trash | mine renamed |
| my file, their folder | refused | mine to the trash | mine renamed |
| renamed differently | the base moves to the server's name: mine reads as the only rename | the base moves to my name | refused |
| two items want one name | refused | refused | mine renamed |
| move cycle | refused: rename or move one item by hand | | |

- A conflict copy is named `name (conflict <device> <YYYY-MM-DD HHMMSS>).ext` (UTC; the device name comes from `platform::device_name`).
- CLI: `bsync conflicts LOCAL REMOTE` (from the journal, no network) and `bsync resolve LOCAL REMOTE PATH --keep local|server|both` (resolves, then syncs). The desktop app resolves through `EngineHandle::resolve`, and the folder's next run carries the choice out.

## Engine handle

`engine::supervisor::EngineHandle` is what the desktop app holds: every folder in `config.toml`, run together. It's cheap to clone, and its calls work from any executor.

- **Its own runtime.** The engine runs on two tokio worker threads; the UI thread never blocks on it. Each call spawns its work there and returns a future the UI awaits. `spawn` runs other network calls (the login) on that runtime too.
- **One task per folder.** It takes the folder's lock (below), opens the journal, reads the ignore rules and connects through a `Backend`. An ignore file that can't be read or isn't UTF-8 stops the folder with an error, as a bad pattern does: syncing without the user's patterns would sync what they leave out. While the server can't be reached it retries, doubling from 15 s to 10 minutes, and at once on "Sync now", a network change or a wake. A 401, when connecting or later while running, means "log in again", and the folder waits for `add_account`. A server in maintenance mode is shown as retrying, with that reason (a 503 from the capabilities is checked against `status.php`). Once connected, it runs a `FolderRunner` with the local watcher and notify_push. Generations stop a stopped folder's late events from touching its restarted successor, and a restarted folder's new task waits for the old one to end.
- **One process per folder.** Each folder task, and each `bsync` command that changes a folder (`sync`, `daemon`, `resolve`, `exclude`, `include`, `adopt`), holds an OS file lock for the folder: `<data>/locks/<hash of the canonical path>.lock` (`engine::local_folder::FolderLock`). The app shows a folder `bsync` holds as "another BetterSync process is syncing this folder" and tries again every 2 s; `bsync` refuses with the same words.
- **Status out:** one `EngineStatus` through a `watch` channel. It holds:
  - accounts
  - folders: state, last sync, conflicts, errors (and how many of them are a full server or disk), waiting folders (`waiting_folders`: each with its path and size), a tripped safety check (cleared as soon as a confirmed run gets past it), transfers with progress (those moving first, then those about to start, then small files sent together in one bulk upload, which have no progress until the server answers), a warning (no file system watcher, notify_push refusing the login), and how many runs have started (`runs_started`: the app shows "Syncing…" from a click on Sync now, Retry now or Sync anyway until the run it asked for is over). A paused folder's conflicts and errors are read from its journal.
  - per folder, what can't be synced and why (`not_synced`, at most 200 shown): names the disk, Windows or the server refuse, symbolic links, server entries that can't be used, folders kept because of them. Each run replaces what it looked at: the plan's problems, the local folders it scanned, the server folders it listed. Symbolic links can be left out of the list (`EngineOptions::hide_symlinks`, changed live with `EngineHandle::set_hide_symlinks`); they're still scanner problems, so nothing about how they are synced, or how they protect their folder, changes.
  - the last 100 activities
  - the overall state for the tray icon
  Transfers starting, moving and finishing (many a second in a large sync) are published at most every 100 ms, the last change always included, by one task that a `Notify` wakes; everything else goes out at once. Only the first 10 of a folder's transfers are listed (`transfers_total` counts them all), and the activity and `not_synced` lists are `Arc`s shared from one status to the next until they change, so a status costs little to build and to clone. `revision` changes with everything but the transfers: Settings and the Issues window skip a status with the revision they last drew, so a large sync redraws only the popover (and the tray's text when it changes). Events that deserve a notification (new conflicts, a safety check, a lost login, new large folders waiting) go out through a `broadcast` channel.
- **Changes in:** add or remove accounts and folders, pause, sync now, confirm a safety check, retry now, resolve conflicts, exclude and include folders (one at a time, or all that wait). Each of those last ones republishes the folder's counts at once, so the app doesn't show a choice as pending until the next run. Changes to the config are saved at once, to the file as it is on disk then (`Config::update`, under a lock file), so what `bsync login` saved meanwhile stays. A per-folder lock makes changes to the journal (resolving, excluding) wait for the current run to end.
- **New folders:**
  - `add_folder` refuses a whole disk, the home folder (or one around it), a folder inside or around BetterSync's own files (data, config, logs), and one inside or around a synced folder. Paths are compared canonical (symlinks and `..` resolved), and where the disk ignores case, so does the comparison (`engine::local_folder::check`). Adds run one at a time and check again just before saving. The setup wizard asks the same check (`check_local_folder`) before it goes on.
  - It takes over an official client's folder (`adopt`).
  - It records `exclude` before the first run, so those folders are never downloaded, and marks the journal for a first sync (above: the new-folder limit doesn't apply to it).
  - `browse` lists a server's folders before the folder exists, for the setup wizard.

## Desktop app

`apps/desktop`: GPUI (`gpui-pre`) and `gpui-component`, with `tray-icon` for the tray.

- **No polling.** A task follows the engine's status channel and stores each status in a GPUI entity. The tray, the popover and every window observe that entity and re-render. Tray clicks and menu items arrive through a channel from `tray-icon`'s handlers.
- **Windows** are created on demand, one of each kind, and removed when closed. With no window open, only the tray icon is left (`ActivationPolicy::Accessory` on macOS: no Dock icon). The popover is a borderless window under the icon. `tray-icon` reports the icon's rectangle in physical pixels, and the display whose bounds contain it tells the scale.
- **Closing a window from itself** (a Done or Close button, ⌘W) goes through `app::close_window`, which defers the removal with `cx.defer`. GPUI takes a window out of its list while one of its own handlers runs, so updating it from there fails with "window not found" and the window stays. `app::close` forgets the window at once, so a window closed and opened again in the same handler (log in again, add another folder) gets a new one. Whether a window is still open is asked of `cx.windows()`, which lists a window even while it is being updated.
- **Layout:** the popover has a fixed size (360 × 470). Its banners wrap their text beside their buttons and, past 190 px together, scroll, so the activity list and the footer stay in view. Messages at the top of Settings, Setup and the Issues windows wrap and scroll past 120 px; setup steps scroll when they don't fit, and rows of buttons wrap in narrow windows.
- **Setup:** the server's status, then Login Flow v2 in the browser, then the account goes to the engine (which keeps the app password in the keychain). Next the local and server folder, the takeover offer, and a lazy folder tree (`browse`), then `add_folder`. The last step shows "Start BetterSync when I log in", turned on for the first folder of a release build (`platform::autostart`); a development build doesn't register itself.
- **Large folders that wait** are listed with their sizes in Settings (next to their sync folder, each with Download and Don't sync, and Download all), offered in the popover's banner (Download, or Choose… for the settings), marked with a Download button in the folder tree, and announced by a notification whose Download action calls `include_waiting`.
- **Pause for 1 hour** (tray menu) pauses every folder and resumes them after an hour, on a GPUI timer. Pausing or resuming in between bumps a generation counter (`TimedPause`), so the timer then does nothing.
- **Preferences** the engine doesn't own (notifications, the safety threshold, the large-folder limit) are in `<config>/desktop.toml`.
- **One instance** (`platform::instance`): a lock file, plus a loopback socket on which a second start asks the first to show itself.
- **Debug-build hooks** for trying the app with UI automation, which only sees regular apps and can't use the user's browser: `BETTERSYNC_IN_DOCK` makes the app a regular one (Dock icon, app menu), and `BETTERSYNC_NO_BROWSER` logs the login URL instead of opening it. Release builds ignore both.

## nc-api (protocol client)

- **One `Client` per account.** It's cheap to clone and shares one connection pool. `Client::connect` checks the server version against `MIN_SERVER_MAJOR` and looks up the user id for DAV paths, which can differ from the login name.
- **Errors say what to do.** Every error has an `ErrorClass` (`Transient`, `Auth`, `Item`, `Fatal`), following §3.4 of the plan. `nc-api` never retries behind the caller's back. `RetryPolicy::run` retries transient errors where the caller decides an operation is safe to repeat, except maintenance mode, which lasts minutes at least. `is_maintenance`, `is_quota_exceeded`, `is_disk_full` and `is_locked` pick out the cases the engine treats specially. `crates/nc-api/tests/http_errors.rs` checks the rare answers against a mock server (`wiremock`): 401, 423, 429 and 503 with `Retry-After` (seconds and dates), maintenance mode, 507, 412, a 200 where a 207 belongs, and an 8 MB error body.
- **Listings fail loudly.** PROPFIND responses are parsed while they stream in. A cut-off or malformed response is an error, never a shorter listing, so the engine can't read missing entries as deletions.
- **Fuzzed:** the listing parser (also checking that the result doesn't depend on how the body arrives in chunks), error bodies, hrefs and path conversion. See [fuzz/README.md](../fuzz/README.md). An href is decoded segment by segment, and a decoded `/`, `.` or `..` is refused, so no href names a path outside the folder.
- **Paths** are relative to the user's root, `/`-separated, with no leading or trailing slash. Each segment is percent-encoded on the way out and decoded on the way back. Unicode normalization is the engine's job.
- **Uploads:** a single `PUT` with `If-Match` or `If-None-Match: *` for normal files. `ChunkedUpload` for large files; it can be resumed from its id after a restart. `bulk_upload` for many small new files; it has no ETag or create-only checks (the server replaces what it finds), so the engine uses it only in folders it has just created.
- **TLS** is rustls with aws-lc-rs, which includes post-quantum key exchange. Certificates are checked by the OS verifier, so a server the user's browser trusts is trusted here. A refused certificate is `Fatal`, not a network error to retry silently (`Error::is_certificate`), and its message says what to fix. The same config is used for HTTP and for the notify_push WebSocket.
- **Self-signed certificates** are trusted by the exact certificate, never by turning checks off. An account can hold `trusted_certificate`, the SHA-256 fingerprint of its server's certificate. `nc_api::trust_certificate(host, fp)` registers it for the process (the engine does so whenever it makes the account's client), and the verifier then accepts that one certificate from that host when the OS refuses it, whatever its issuer, names or dates. Any other certificate the OS refuses is still refused, and the handshake must still be signed with the certificate's key. A refused certificate is remembered per host (`nc_api::refused_certificate`), so the setup window, Settings and `bsync login` can show its fingerprint and offer to trust it. Trust is per host name: the same server reached by its IP address needs its own.
- **notify_push:** `PushListener` reconnects with backoff (1 s up to 5 min) and pings idle connections. Each `Connected` event means "events may have been missed, check everything once". A refused login is reported (`LoginRefused`), and tried again with the same backoff.
- **User agent:** `BetterSync/<version> (<os>; <arch>)`. It deliberately doesn't imitate the official client's `mirall` token. On the server that token only skips CSRF checks for cookie sessions (BetterSync keeps no cookies), labels file locks "Desktop client" and blocks outdated official clients.

## Accounts and secrets

- **Config:** `engine::config` reads and writes `config.toml` (§2 of the plan). It's saved atomically: write a temporary file, then rename it. The app and `bsync` both change it, each by reading the file again, changing it and saving it, under `config.toml.lock` (`Config::update`).
- **App passwords** live in the OS keychain, with service `BetterSync` and the account id as key (`platform::secrets`). They are never stored in the config.
- **Development builds** aren't signed, so on macOS the Keychain prompts after every rebuild. With `BETTERSYNC_HOME` set, `BETTERSYNC_SECRETS=file` stores secrets in `<config>/dev-secrets.json` (mode 0600) instead. Without `BETTERSYNC_HOME` that variable is ignored.

## Application directories

Resolved by `platform::AppDirs`. Use `bsync paths` to see them.

| | macOS | Windows | Linux |
|---|---|---|---|
| config | `~/Library/Application Support/dev.bettersync.BetterSync` | `%APPDATA%\bettersync\BetterSync\config` | `~/.config/bettersync` |
| data (journals, conflict staging) | `~/Library/Application Support/dev.bettersync.BetterSync` | `%LOCALAPPDATA%\bettersync\BetterSync\data` | `~/.local/share/bettersync` |
| logs | `<data>/logs` | `<data>\logs` | `<data>/logs` |

`BETTERSYNC_HOME=<dir>` overrides all of them, which is useful for tests and development.

## Desktop app (GPUI)

- **Threads.** GPUI owns the main thread and its event loop. The engine runs on its own tokio runtime. Engine events reach the UI through channels that a GPUI task awaits on the main thread, and are stored in GPUI entities that call `cx.notify()` to re-render.
- **No polling.** Other event sources, such as tray menu clicks, follow the same pattern: callback → channel → awaited on the main thread. The idle app should have no periodic wakeups.
- **Tray.** `tray-icon` uses AppKit on macOS, Win32 on Windows and D-Bus StatusNotifierItem on Linux, so no GTK is needed. It's created inside GPUI's `run` callback, on the main thread.
- **Windows** are opened on demand and fully removed when closed. Closing the last window doesn't quit the app. Quit comes from the tray menu, the app menu or `secondary-q` (⌘Q on macOS, Ctrl+Q elsewhere).
- **GPUI is pinned to an exact version** in the root `Cargo.toml`. It's pre-1.0, so upgrades are deliberate, one-commit changes.
- **Updates** (`update.rs`) use cargo-packager's updater, which blocks: checks and downloads run on threads of their own and report back through a channel, like the tray. The daily check is a GPUI timer, the one periodic wakeup. Installing replaces the app while the engine runs (on Windows it stops the engine first, since the installer ends the process; a failed install there restarts the app, since the engine can't start again in the same process), and the new app is started by a small shell process that waits for the old one to exit, because of the single-instance lock. Packaging and the update files are described in [RELEASING.md](RELEASING.md).
