# Contributing to BetterSync

## Prerequisites

- **Rust** at the version pinned in `rust-toolchain.toml` (rustup picks it up automatically).
- **macOS:** Xcode (not just the Command Line Tools). GPUI compiles its Metal shaders at build time.
- **Windows:** the Windows SDK, which comes with Visual Studio Build Tools.
- **Linux:** GPUI's system libraries (Debian/Ubuntu names):
  ```bash
  sudo apt-get install pkg-config libxcb1-dev libx11-xcb-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libfontconfig-dev libfreetype-dev libvulkan-dev
  ```
  Running the app also needs a Vulkan driver.
- **Docker** (Docker Desktop, OrbStack or similar) and **Node.js** 22+ for the integration test server and its smoke test. Node is only needed until the smoke test moves to Rust in Phase 1.

> **Working inside a synced folder?** If the repo lives in a folder that a sync client watches, exclude `target/` from syncing. It is large and changes constantly.

## Everyday commands

| What | Command |
|---|---|
| Build everything | `cargo build --workspace` |
| Run all Rust tests | `cargo test --workspace` |
| Lint (CI-strict) | `cargo clippy --workspace --all-targets -- -D warnings` |
| Format | `cargo fmt --all` |
| CLI | `cargo run -p bsync -- --help` |
| Desktop app | `cargo run -p bettersync-desktop` |
| Desktop release build | `cargo build --release -p bettersync-desktop` |

### Keeping development state separate

Set `BETTERSYNC_HOME` to put config, data, logs and cache under one directory instead of the OS defaults. That keeps a development build away from a real installation:

```bash
BETTERSYNC_HOME="$PWD/.dev-home" cargo run -p bsync -- paths
```

`.dev-home/` is git-ignored.

### Logging

Logs go to daily files in the logs directory (`bsync paths` shows where). Control verbosity with `BETTERSYNC_LOG`, which uses `RUST_LOG` syntax:

```bash
BETTERSYNC_LOG=debug,nc_api=trace cargo run -p bsync -- paths
```

The CLI also logs warnings to stderr. Use `-v` for debug and `-vv` for trace.

## Integration test server

```bash
docker compose -f docker/compose.yml up -d --wait
node docker/smoke-test.mjs
```

See [docker/README.md](docker/README.md) for users, ports and teardown.

## Conventions

- **Library crates** use `thiserror` error enums. **Binaries** use `anyhow`.
- **No `println!`.** Log with `tracing`, and write CLI output through an explicit `stdout` handle.
- **`unsafe` is denied workspace-wide.** Platform FFI must opt in locally with `#[allow(unsafe_code)]` and a `// SAFETY:` comment.
- **Dependencies:** add a new one to `[workspace.dependencies]` in the root `Cargo.toml` first, then reference it with `dep.workspace = true`.
- **The reconciler stays pure:** no I/O, no clock, no randomness. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).
- **Commits:** small and focused, with an imperative subject line, such as "Add PROPFIND parser".

## License

By contributing you agree that your contributions are licensed under GPL-3.0-or-later.
