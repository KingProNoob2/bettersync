# Benchmarks

The benchmark suite for the targets in [PLAN.md §4](PLAN.md#4-performance-targets),
and how to take the same numbers for the official Nextcloud client.

Everything runs against the Docker test server (`docker/compose.yml`), so
the numbers include a real Nextcloud, database and network stack, all on
one machine. They compare clients on the same machine and data. They don't
predict what a real server over a real network will do.

## Running

Start the test server (see [docker/README.md](../docker/README.md)), then:

```bash
cargo run --release -p engine --example bench -- all
```

Or one scenario at a time (sizes are optional):

```bash
cargo run --release -p engine --example bench -- upload --files 10000
```

Each result is printed and appended to `target/bench/results.jsonl`.
`BETTERSYNC_LOG=info` shows the engine's logs on stderr.

| Scenario   | What it does | Default size |
|------------|--------------|--------------|
| `seed`     | Writes the small-file dataset `bench/small-N` straight into the server's data folder and indexes it with `occ files:scan` (much faster than uploading). The other scenarios do this when they need it. | 10 000 |
| `upload`   | Initial sync of N new local files (1–8 KB, 100 per folder) to a new server folder. | 10 000 |
| `download` | Initial sync of `bench/small-N` into an empty folder. The copy is kept for `startup` and `idle`. | 10 000 |
| `startup`  | From "process start" (connect with the stored app password, read capabilities, open the journal) to "up to date", nothing changed. Median of `--runs`. | 100 000 |
| `idle`     | The folder runner as the apps run it (file watcher, notify_push, poll fallback) on that copy: memory and CPU over `--secs` once it's up to date. | 100 000, 30 s |
| `notify`   | Another client puts a file; time until its download starts here. Median of `--runs`. | 5 runs |
| `large`    | One file of `--mb` MB up, then down into a second copy: throughput and peak memory. | 1024 MB |
| `gen`      | Only writes the small dataset to `target/bench/gen-N`, for timing other clients on the same files. | 10 000 |

Memory is macOS's physical footprint (what Activity Monitor shows), or the
resident set on Linux. The bench process holds just the engine, like the
desktop app with its window closed, minus the GUI's own share (the empty
shell measured 17 MB; see PLAN.md §4).

### The test server's database

The compose file runs MariaDB without flushing to disk on every commit
(`--innodb-flush-log-at-trx-commit=2 --sync-binlog=0`) and the seed hook puts
Nextcloud's file locks in Redis. Under Docker Desktop each disk flush is
slow: before this a single `curl` PUT took 1.4 s and a DELETE 2 s, so a
benchmark measured the database, not the client. Now both take about
0.23 s. A server set up before this change needs it once:

```bash
docker exec bettersync-test-db-1 mariadb -uroot -proot-test -e "SET GLOBAL innodb_flush_log_at_trx_commit=2; SET GLOBAL sync_binlog=0"
```

```bash
docker exec -u www-data bettersync-test-nextcloud-1 php occ config:system:set memcache.locking --value '\OC\Memcache\Redis'
```

(The `SET GLOBAL` lasts until the database restarts; recreating the
container with `docker compose -f docker/compose.yml up -d` makes it
permanent.)

## Results

macOS arm64, release build, Docker Desktop, Nextcloud 35, 2026-12-07.
**Taken before runs left out settled folders** (see "Cost of a run" below):
the idle memory and the cost of a run at 100 000 files still need
re-measuring with `startup` and `idle`.

| Scenario | Target (§4) | BetterSync |
|---|---|---|
| Startup, 100 000 files, nothing changed | < 3 s | **2.47 s** (median of 5) |
| Idle CPU, 100 000 files | ~0 % | **0.03 %** (no run in 60 s; notify_push connected) |
| Idle memory, 100 000 files | < 30 MB | **39–72 MB**, not met (see below; to be re-measured) |
| Server change to download started | < 2 s | **1.55 s** (median of 5), 1 s of it the runner's debounce |
| Initial upload, 10 000 small files (1–8 KB) | ≥ 5× the official client | **72 s**, 138 files/s (bulk upload) |
| Initial download, 10 000 small files | — | **85 s**, 118 files/s |
| Initial download, 100 000 small files | — | **917 s**, 109 files/s |
| 1 GB file | line rate, constant memory | up **3.1 s** (332 MB/s), down **2.1 s** (497 MB/s), peak memory 41–43 MB |

The 1 GB numbers are with fixed 10 MiB chunks, 3 at a time. Chunks now
grow with the measured rate, up to 64 MiB, from the second chunked upload
of a process on (the first has no rate to go by yet), and fewer are sent
at a time as they grow, so at most 64 MiB of chunk data is in memory.
`large` uploads one file, so it still measures 10 MiB chunks.

Over localhost the server is the limit for small files: a single `curl` PUT
takes about 0.23 s, and Nextcloud does per-file database work for every file
in a bulk upload as well. The comparison with the official client is still
to be run (below).

**Idle memory.** The engine holds about 3.4 MB of live heap with 100 000
files tracked (`heap`). The rest is free memory the system allocator keeps
after the full run at startup, which peaked at about 240 MB (2.3 KB per
file): `vmmap` shows about 60 MB of completely empty malloc regions, still
counted in the footprint. macOS hands them back lazily (the same process
measured 72, 63 and 39 MB in three runs), and `malloc_zone_pressure_relief`
releases nothing. Meeting the target needs a lower peak per run, which is
what the change below is for.

**Cost of a run at this size.** The run after startup, which only checked
the server (notify_push connecting), took 2.4 s of CPU, about as much as
the full startup run. At 100 000 files a run's cost was mostly loading the
journal and reconciling the whole folder, not scanning, so every server
change cost about that much too. Idle CPU is still near zero because
nothing changes.

## Cost of a run

Since the numbers above, a run holds only what can change its plan
(`reconcile::trim`, see [RECONCILER.md](RECONCILER.md#trimming-trimrs)):

- The contents of a folder that is unchanged on both sides and in the
  journal, all the way down, are left out before reconciling. Before, every
  file became a reconciler node, three simulated tree entries (each with
  its own copy of the path) and a name-clash entry, about 1.4 KB per file
  on top of the inputs.
- Server folders whose ETag didn't change are no longer copied out of the
  journal into the server snapshot, and a targeted run no longer copies the
  unscanned local side out of it. Both are filled in from the journal only
  where trimming doesn't leave them out.
- A targeted run (a server check, a watcher event) doesn't read the journal
  rows inside server folders that are unchanged and not scanned.
- The journal's items, the local scan and the local items are each held
  once, in a vector sized up front, instead of being copied or grown by
  doubling.

What a run costs per file, measured with a counting allocator against the
in-memory test server, at 1 022 and 3 066 items (the difference per item,
so fixed costs like the scanner's threads drop out; debug build, same
allocations as release):

| Run | Before | After |
|---|---|---|
| Full run, nothing changed | 1 792 B, 81 allocations | 371 B, 17 allocations |
| Server check (nothing local dirty) | 1 715 B, 71 allocations | 0 B, 1 allocation (the test server's own listing); 25 KB in all |
| One change on each side (targeted) | 1 652 B, 73 allocations | 6 B, 3 allocations |

What a full run still holds per file is the journal's items (about 280 B
here) and the local scan (about 140 B), both needed to compare the two. The
test is quick (under a second):

```bash
cargo test -p engine --test run_cost -- --nocapture
```

**At 122 000 items without the Docker server** (`tests/scale.rs`: 100 000
files in 22 000 folders, the in-memory server, an M-series Mac, release
build):

| Run | Time | Peak heap |
|---|---|---|
| Full run, nothing changed (startup, waking from sleep) | 0.39 s | 49 MB |
| Full run, every server folder with a new ETag (after uploading into each) | 0.80 s | 85 MB (was 1.3 s, 238 MB) |

The second case used to hold every file, because a folder whose ETag
changed counted as unsettled; see [RECONCILER.md](RECONCILER.md#trimming-trimrs).
The real server adds the 22 000 PROPFINDs, 8 at a time. Peak heap is what
was allocated; the process's footprint after the run is higher, since macOS
keeps freed memory for a while.

```bash
cargo test --release -p engine --test scale -- --ignored --nocapture
```

**Not yet re-measured at 100 000 files with the Docker server.** From the per-file numbers, the
startup run's peak should drop from about 240 MB to about 40–50 MB, and a
server check should cost a few milliseconds of CPU instead of 2.4 s. Run
`startup` and `idle` again (on mains power, with the Docker server) to
replace the numbers in Results:

```bash
cargo run --release -p engine --example bench -- startup
```

```bash
cargo run --release -p engine --example bench -- idle
```

## The official client on the same data

The official client ships a command-line sync tool, `nextcloudcmd`, that
runs the same sync engine as the desktop app. On macOS it's inside the app:

```bash
NCCMD=/Applications/Nextcloud.app/Contents/MacOS/nextcloudcmd
```

The Docker server's test user is `alice` with the throwaway password from
docker/README.md. Use a fresh, empty local folder for each initial sync.

**Download, 10 000 small files** (`bench/small-10000`, created by the
`download` or `seed` scenario):

```bash
mkdir -p /tmp/nc-down && time $NCCMD --non-interactive -u alice -p bettersync-alice-dev --path /bench/small-10000 /tmp/nc-down http://localhost:8080
```

**Startup, nothing changed:** run the same command again on the same
folder. With 100 000 files, use `bench/small-100000` (created by the
`startup` scenario) for both runs; the second one is the number.

**Upload, 10 000 small files:** write the same files locally, make an empty
server folder, and sync it:

```bash
cargo run --release -p engine --example bench -- gen --files 10000
```

```bash
curl -fsS -u alice:bettersync-alice-dev -X MKCOL http://localhost:8080/remote.php/dav/files/alice/bench/up-official
```

```bash
time $NCCMD --non-interactive -u alice -p bettersync-alice-dev --path /bench/up-official target/bench/gen-10000 http://localhost:8080
```

**Large file:** put one file (for example
`dd if=/dev/urandom of=/tmp/nc-large/big.bin bs=1m count=1024`) in an
empty folder and sync it to an empty server folder the same way. Then sync
that server folder into a second empty folder for the download.

**Idle memory and CPU:** these need the desktop app, which keeps running.
Add a folder sync connection for `bench/small-100000`, wait until it says
it's synced, close its window, then:

```bash
footprint $(pgrep -x nextcloud) | head -2
```

```bash
ps -o time= -p $(pgrep -x nextcloud); sleep 60; ps -o time= -p $(pgrep -x nextcloud)
```

The difference between the two CPU times, over 60 s, is the idle CPU.

**Server change to local file:** with the desktop app syncing a folder,
this script puts files on the server and times how long each takes to
appear locally. It works for either client, so take it for both:

```bash
scripts/bench-appear.sh ~/path/to/synced/folder bench/notify-folder 5
```

It measures until the file is there, which includes the download. The
`notify` scenario measures until the download starts, so expect the script
to report a little more for the same client.

Note what the comparison is: `nextcloudcmd` runs a single sync and exits,
so it includes its own startup. That's the same for BetterSync's `upload`
and `download` scenarios, which start from a fresh journal.
