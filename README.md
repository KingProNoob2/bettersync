# BetterSync

A fast, reliable, cross-platform desktop sync client for [Nextcloud](https://nextcloud.com),
written entirely in Rust, with a native GPU-rendered interface built on [GPUI](https://crates.io/crates/gpui).

> **Status: getting ready for a public beta (Phase 10 of 10, packaging).** Installers and updates are set up ([docs/INSTALL.md](docs/INSTALL.md), [docs/RELEASING.md](docs/RELEASING.md)); there's no release yet. `bsync daemon LOCAL REMOTE` keeps a folder in sync continuously: it watches the folder, listens for server changes (notify_push, or a check every 30 s without it), and syncs what changed, a second or so later. `bsync sync` runs one sync. `bsync exclude` and `bsync include` choose which server folders are synced, and `bsync adopt` takes over a folder from the official client without downloading it again. Conflicts are left as they are until you choose: `bsync conflicts` lists them, with the server's version to compare, and `bsync resolve` keeps yours, the server's or both. The desktop app (`cargo run -p bettersync-desktop`; `scripts/build.sh` builds the app and `bsync` to run, `scripts/package.sh` the installers) sets up an account and folders, shows status, conflicts and errors, and changes settings, all without the CLI. Phase 9 (hardening) added fuzzing, edge cases and a benchmark suite ([docs/BENCHMARKS.md](docs/BENCHMARKS.md)). See [docs/PLAN.md](docs/PLAN.md); how it works is in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and [docs/RECONCILER.md](docs/RECONCILER.md).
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
| `docs/` | User guides (install, migrating, troubleshooting), plan, architecture, the reconciler's decision table, benchmarks, releasing |
| `fuzz/` | Fuzz targets for the server's responses and path handling (nightly, its own workspace) |
| `scripts/` | Helper scripts: building the installers, the updater's `latest.json`, timing server changes for any sync client |

## Using it

- [Installing](docs/INSTALL.md)
- [Moving from the official Nextcloud client](docs/MIGRATING.md)
- [Troubleshooting](docs/TROUBLESHOOTING.md)

## Building

See [CONTRIBUTING.md](CONTRIBUTING.md). Installers and releases: [docs/RELEASING.md](docs/RELEASING.md).

## License

[GPL-3.0-or-later](LICENSE).
