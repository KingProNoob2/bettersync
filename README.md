# BetterSync

A fast, reliable, cross-platform desktop sync client for [Nextcloud](https://nextcloud.com),
written entirely in Rust, with a native GPU-rendered interface built on [GPUI](https://crates.io/crates/gpui).

> **Status: early development (Phase 3 of 10 done).** Nothing syncs yet. The protocol client works: `bsync` can log in, list, upload and download files, and watch for server changes. The local layer is in place: the journal, the parallel scanner (`bsync scan`), ignore rules and the hasher. The reconciler decides what a sync does and is tested cell by cell and with random histories ([docs/RECONCILER.md](docs/RECONCILER.md)); the executor that carries its plans out is next. See [docs/PLAN.md](docs/PLAN.md).
>
> BetterSync is an independent project and is not affiliated with or endorsed by Nextcloud GmbH.

## Goals

- **Never lose data.** When in doubt, pause and ask. Deletions go to the trash.
- **Do no work when nothing changed.** Server push via notify_push, ETag-pruned discovery, event-driven local watching.
- **Fast transfers.** Parallel transfers, bulk upload for small files, resumable chunked upload for big ones.
- **Light.** Tray-first, no webview. The window only exists while it's open.
- **Easy switch from the official client.** Adopt already-synced folders without re-downloading.

## Repository layout

| Path | What |
|---|---|
| `crates/nc-api` | Nextcloud protocol client (WebDAV, OCS, Login Flow v2, notify_push) |
| `crates/journal` | Per-folder SQLite sync journal |
| `crates/engine` | Sync engine: discovery, reconciler, executor, watchers |
| `crates/platform` | OS-specific helpers: app directories, logging, later keychain and trash |
| `crates/testkit` | In-memory fakes and scenario DSL for tests |
| `apps/cli` | `bsync` command-line client |
| `apps/desktop` | Desktop app: GPUI window and tray icon (`bettersync` binary) |
| `docker/` | Local Nextcloud with notify_push for integration tests |
| `docs/` | Plan, architecture and the reconciler's decision table |

## Building

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[GPL-3.0-or-later](LICENSE).
