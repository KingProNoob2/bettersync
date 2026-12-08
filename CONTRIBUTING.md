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
- **Docker** (Docker Desktop, OrbStack or similar) for the integration test server.

> **Working inside a synced folder?** If the repo lives in a folder that a sync client watches, exclude `target/` from syncing. It is large (tens of GB) and changes constantly. Or build elsewhere: `build.target-dir` in `~/.cargo/config.toml` (or `CARGO_TARGET_DIR`) moves it out of the repo, and the scripts follow it.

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
| App and `bsync`, ready to run | `scripts/build.sh` (`--debug`, `--install`; see `--help`) |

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
BETTERSYNC_TEST_SERVER=http://localhost:8080 cargo test -p nc-api --test server
```

Without `BETTERSYNC_TEST_SERVER` these tests skip themselves, so `cargo test --workspace` works without Docker. `BETTERSYNC_TEST_BIG_MB` sets the size of the interrupted chunked-upload test (default 48; use 2048 for the full Phase 1 check, best with `--release`). See [docker/README.md](docker/README.md) for users, ports and teardown.

### Trying the CLI against the test server

Development builds aren't signed, so on macOS the Keychain would ask for your password after every rebuild. With a development home, keep app passwords in a file instead:

```bash
export BETTERSYNC_HOME="$PWD/.dev-home" BETTERSYNC_SECRETS=file
cargo run -p bsync -- login http://localhost:8080 --user alice   # password: see docker/README.md
cargo run -p bsync -- ls -l
```

`BETTERSYNC_SECRETS=file` is ignored unless `BETTERSYNC_HOME` is set, so a real installation always uses the OS keychain. Without `--user`, `login` opens the browser (Login Flow v2), which is what real users do.

## Conventions

- **Library crates** use `thiserror` error enums. **Binaries** use `anyhow`.
- **No `println!`.** Log with `tracing`, and write CLI output through an explicit `stdout` handle.
- **`unsafe` is denied workspace-wide.** Platform FFI must opt in locally with `#[allow(unsafe_code)]` and a `// SAFETY:` comment.
- **Dependencies:** add a new one to `[workspace.dependencies]` in the root `Cargo.toml` first, then reference it with `dep.workspace = true`. Its license must be compatible with GPL-3.0-or-later (MIT, Apache-2.0, BSD, ISC, Zlib, MPL-2.0 and the like are; proprietary or "non-commercial" ones aren't). After adding, removing or updating dependencies, run `scripts/third_party_licenses.py` and commit `THIRD_PARTY_LICENSES.txt`: CI fails while it's out of date.
- **Code from elsewhere:** code or data taken from another project (the official client included) keeps its copyright and license: its license must allow GPL-3.0-or-later, and a comment where it's used plus an entry in the "Other material" part of `scripts/third_party_licenses.py` say where it came from.
- **The reconciler stays pure:** no I/O, no clock, no randomness. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).
- **Commits:** small and focused, with an imperative subject line, such as "Add PROPFIND parser".

## License

By contributing you agree that your contributions are licensed under GPL-3.0-or-later. You keep the copyright on them; "The BetterSync authors" in the copyright notices means everyone in the git history.
