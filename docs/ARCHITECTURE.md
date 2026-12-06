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

## nc-api (protocol client)

- **One `Client` per account.** It's cheap to clone and shares one connection pool. `Client::connect` checks the server version against `MIN_SERVER_MAJOR` and looks up the user id for DAV paths, which can differ from the login name.
- **Errors say what to do.** Every error has an `ErrorClass` (`Transient`, `Auth`, `Item`, `Fatal`), following §3.4 of the plan. `nc-api` never retries behind the caller's back. `RetryPolicy::run` retries transient errors where the caller decides an operation is safe to repeat.
- **Listings fail loudly.** PROPFIND responses are parsed while they stream in. A cut-off or malformed response is an error, never a shorter listing, so the engine can't read missing entries as deletions.
- **Paths** are relative to the user's root, `/`-separated, with no leading or trailing slash. Each segment is percent-encoded on the way out and decoded on the way back. Unicode normalization is the engine's job.
- **Uploads:** a single `PUT` with `If-Match` or `If-None-Match: *` for normal files. `ChunkedUpload` for large files; it can be resumed from its id after a restart. `bulk_upload` for many small new files; it has no ETag checks, so it's only for files that don't exist on the server yet.
- **TLS** is rustls with aws-lc-rs, which includes post-quantum key exchange. Certificates are checked by the OS verifier, so a server the user's browser trusts is trusted here. The same config is used for HTTP and for the notify_push WebSocket.
- **notify_push:** `PushListener` reconnects with backoff (1 s up to 5 min) and pings idle connections. Each `Connected` event means "events may have been missed, check everything once".
- **User agent:** `BetterSync/<version> (<os>; <arch>)`. It deliberately doesn't imitate the official client's `mirall` token. On the server that token only skips CSRF checks for cookie sessions (BetterSync keeps no cookies), labels file locks "Desktop client" and blocks outdated official clients.

## Accounts and secrets

- **Config:** `engine::config` reads and writes `config.toml` (§2 of the plan). It's saved atomically: write a temporary file, then rename it.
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
