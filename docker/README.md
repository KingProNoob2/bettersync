# Test server

A throwaway Nextcloud with notify_push for integration tests. It's bound to `127.0.0.1` only.

```bash
docker compose -f docker/compose.yml up -d --wait     # first start takes 1–3 minutes
BETTERSYNC_TEST_SERVER=http://localhost:8080 \
  cargo test -p nc-api --test server                  # protocol tests, incl. notify_push
docker compose -f docker/compose.yml down -v          # stop and delete all data
```

| What | Where |
|---|---|
| Nextcloud | http://localhost:8080 |
| notify_push | `ws://localhost:7867/ws` (advertised in capabilities) |
| Server version | `NEXTCLOUD_VERSION` env var (default `35`). CI tests all maintained versions |

## Test users

Test credentials only, for this local server:

| User | Password | Notes |
|---|---|---|
| `admin` | `bettersync-admin-dev` | Admin |
| `alice` | `bettersync-alice-dev` | Seeded with a small file tree |
| `bob` | `bettersync-bob-dev` | Empty |

Alice's seeded tree, created by `hooks/post-installation/10-bettersync-seed.sh`:

```
Documents/readme.txt, notes.md
Photos/random-1MiB.bin, odd-size.bin
Nested/a/b/c/deep.txt
Unicode/Žluťoučký kůň.txt, 📁 emoji.txt
Spaces and (parens)/file name (1).txt
Empty folder/
```

## How it's wired

- **Server setup:** the official `nextcloud` image runs our post-installation hook once. The hook disables brute-force protection, rate limiting and the password policy (to allow simple test passwords). It installs the notify_push app, creates the users and seeds the files.
- **notify_push** runs in its own container, straight from the binary that ships inside the app, reading the shared `config.php`. Clients connect to it directly on port 7867. There's no reverse proxy, so `occ notify_push:setup` is skipped and `base_endpoint` is set by hand.
- **Speed over durability:** MariaDB doesn't flush to disk on every commit, and file locks are in Redis. Under Docker Desktop each disk flush is slow, and a single PUT used to take 1.4 s. Fine for test data; see [docs/BENCHMARKS.md](../docs/BENCHMARKS.md).
- **Benchmark data** lives under `bench/` in alice's files, created by the benchmark suite.
- **Resetting:** the hook only runs on a fresh install. To reseed, run `down -v` and then `up` again.
