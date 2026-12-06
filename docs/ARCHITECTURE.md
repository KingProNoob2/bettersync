# Architecture

This document describes how the code is organised and the rules that keep it that way. For the sync algorithm, data model and roadmap, see [PLAN.md](PLAN.md).

## Process model

BetterSync v1 is **one process**, all Rust. The desktop app (GPUI) hosts the sync engine and talks to it only through an `EngineHandle`, an async, channel-based API plus a stream of events. Windows are created when the user opens them and removed when they're closed, so most of the time only the engine and the tray icon are running.

The `bsync` CLI links the same engine. Every feature works from the CLI before the UI uses it.

Because the UI depends only on `EngineHandle`, the engine can later move into a separate daemon. That will be needed for the macOS File Provider extension.

## Crates and allowed dependencies

```
apps/desktop ──┐
               ├──► engine ──► journal
apps/cli ──────┘      │   └──► nc-api
                      └──► platform
testkit ──► (implements engine's traits; dev-dependency only)
```

| Crate | Responsibility | Must not |
|---|---|---|
| `nc-api` | Speak the Nextcloud protocol: Login Flow v2, OCS, WebDAV, chunked and bulk upload, notify_push | Know about sync, journals or local files |
| `journal` | SQLite schema, migrations, typed queries for one sync folder | Do network I/O or make sync decisions |
| `engine` | Discovery, reconciler, executor, watchers, scheduler, `EngineHandle` | Depend on GPUI or any UI |
| `platform` | OS specifics behind small APIs: directories, logging, keychain, trash, FS probes, power and network events | Contain sync logic |
| `testkit` | In-memory filesystem and server fakes, scenario DSL | Be a normal dependency (dev-dependency only) |
| `apps/*` | Wiring, argument parsing, presentation | Contain sync logic |

### Engine internals (planned)

```
LocalWatcher ─┐
RemoteWatcher ┼─► Scheduler ─► Discovery ─► Reconciler ─► Executor
              ┘   (debounce)   (snapshots)   (pure plan)   (I/O, journal updates)
```

- **The reconciler is pure.** `(base, local, remote) -> Plan`, with no I/O, no clock and no randomness. That's what allows exhaustive table tests and property-based tests.
- **The executor is the only code that changes files or the server.** Each completed op updates the journal in its own transaction, so a crash never loses progress.
- **Filesystem and server access go through traits**, implemented for real in `engine` and `nc-api`, and as fakes in `testkit`.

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
