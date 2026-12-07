# Fuzzing

Fuzz targets for the code that reads what the server sends and turns names
into paths. They run with [cargo-fuzz] (libFuzzer), which needs a nightly
toolchain, so this folder is its own workspace with its own
`rust-toolchain.toml`. The main build doesn't need nightly.

| Target       | What it feeds                                   | What it checks                                                                 |
|--------------|-------------------------------------------------|--------------------------------------------------------------------------------|
| `listing`    | PROPFIND responses, split into random chunks    | no panic; the result doesn't depend on how the body was split; every path is made of valid segments |
| `error_body` | Sabre and OCS error bodies                      | no panic                                                                       |
| `href`       | `<d:href>` values                               | the path is relative to the user's root, has no `.`, `..` or `/` inside a segment, and `SyncPath::new` takes it or names the control character |
| `sync_path`  | any string                                      | `SyncPath::new` is idempotent and gives NFC; `parent`/`join`/`rebase` agree; the local name round-trips |
| `local_name` | raw bytes as a Unix file name                   | no panic; whatever is accepted round-trips                                     |

`seeds/<target>/` holds the starting inputs, committed: real PROPFIND
responses from the Docker test server, hrefs, Sabre and OCS error bodies,
and Unicode, NFD and Windows-reserved names. `corpus/` (what libFuzzer
grows) and `artifacts/` (crashes) are not committed.

## Running

Once:

```bash
brew install rustup
```

```bash
/opt/homebrew/opt/rustup/bin/rustup toolchain install nightly
```

```bash
cargo install cargo-fuzz
```

Homebrew's own `cargo` comes first in `PATH` and isn't nightly, so put
rustup's in front for these commands. Run from this folder:

```bash
cd fuzz && export PATH=/opt/homebrew/opt/rustup/bin:$PATH
```

```bash
cargo fuzz run listing corpus/listing seeds/listing -- -max_total_time=120
```

Swap `listing` for any target above. A crash is saved in
`artifacts/<target>/`; replay it with
`cargo fuzz run <target> artifacts/<target>/<file>`.

## Results

Phase 9: two minutes per target (0.4 to 6.7 million runs each) found
no crash or failed check. Writing the `href` target's checks led to these
fixes first:

- `href_to_path` decodes each segment on its own and rejects a decoded
  `/`, `.` or `..` (an href like `.../a%2Fb` or `.../%2E%2E/x` could
  otherwise name a path outside the folder);
- the server folder prefix is matched by segments, not as a string prefix.

[cargo-fuzz]: https://github.com/rust-fuzz/cargo-fuzz
