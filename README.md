# BetterSync

A fast, reliable, cross-platform desktop sync client for [Nextcloud](https://nextcloud.com),
written entirely in Rust, with a native GPU-rendered interface built on [GPUI](https://crates.io/crates/gpui).

> **Status: early development (Phase 4 of 10 done).** `bsync sync LOCAL REMOTE` syncs a folder once, in both directions, and survives being killed at any point: rerun it and it finishes the job. Continuous sync (watching for changes) is next. Underneath: the protocol client, the journal, the parallel scanner, ignore rules, the hasher, the reconciler ([docs/RECONCILER.md](docs/RECONCILER.md)) and the executor that carries its plans out. See [docs/PLAN.md](docs/PLAN.md).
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
