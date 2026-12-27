# HTTP benchmarks

From a Git checkout with stable Rust and Node 24, run the following commands.
Node runs the load generator using built-in modules. No npm install is needed.

```sh
cargo build --release --locked
node scripts/bench.mjs --smoke
node scripts/bench.mjs > benchmark.json
```

Smoke mode checks all six workloads with two connections, four warm-up requests
and 20 measured requests each. Use the full run for comparisons. Progress goes
to stderr. A timeout, unexpected status or incorrect response fails the run.

Each of five rounds runs the cases below in order. Each case starts a fresh
release server on loopback with watching disabled in a temporary directory.
Its 10,000 posts have numeric IDs 1–10,000, titles t1–t10000 and tags cycling
through a, b, c and d. After readiness and 5,000 warm-up requests, 16 workers
each keep one request outstanding over persistent HTTP/1.1 connections until
100,000 requests finish in total. The insert case therefore starts measurement
at 15,000 posts and ends at 115,000. It measures HTTP acknowledgement, excluding
any final disk flush. The repository's db.json is never used.

Repeated reads can hit the response cache. Unique reads append a distinct
ignored `&_r=N` across warm-up and measurement, retaining warmed indexes.
Throughput is completed requests divided by elapsed wall time. Latencies
run from client dispatch through body receipt, using nearest-rank percentiles.
Content checks run outside the timer. JSON contains individual trials, the
median of each metric across trials, environment details and SHA-256 hashes.

Compare revisions on the same idle machine with the same toolchain, client
and power settings. Rebuild each revision and alternate run order. Review the
trial spread before attributing differences to code. The single Node client
shares the host with the server and can limit throughput. These short runs
measure end-to-end performance and cannot establish peak server capacity.

## GitHub Actions

[HTTP benchmarks](https://github.com/kr1shhna/json-server-rs/actions/workflows/benchmarks.yml) runs a smoke check
and the full suite on pull requests, every Monday at 04:17 UTC and on manual
dispatch. Pull requests run the same script against the base commit and the
proposed merge on one runner. The job summary compares median throughput.
Download the `http-benchmarks` artifact for raw samples and latency data.
Shared runner load varies, so timing differences alone never fail CI.

## Example run

Apple M5, 10 logical CPUs, Darwin 27.2 arm64, Rust 1.101.0, Node 24.24.0,
server revision `a42f74e` with the benchmark script added locally.
Values are medians across five runs, with minimum and maximum throughput.

| Request | req/s | Range (req/s) | p50 ms | p99 ms |
|---|---:|---:|---:|---:|
| `GET /posts/9000` | 65,847 | 57,696–73,720 | 0.202 | 0.543 |
| `GET /posts?_limit=10` | 67,419 | 56,447–71,548 | 0.213 | 0.489 |
| `GET /posts?tag=a&_limit=10` | 67,124 | 58,387–71,982 | 0.215 | 0.507 |
| `GET /posts?tag=a&_limit=10&_r=N` | 65,400 | 59,132–69,739 | 0.208 | 0.509 |
| `GET /posts?q=t99&_limit=10&_r=N` | 65,098 | 58,929–68,418 | 0.206 | 0.555 |
| `POST /posts` | 66,957 | 59,633–67,952 | 0.204 | 0.543 |

# Historical Windows comparison

These older measurements used a different client, fixture and concurrency. The script above does not reproduce the Node server comparison or mixed load.

Benchmark: json-server-rs vs Node json-server 1.0.0-beta.15

Windows 11, 12 cores, release build, Node v24.14.0. Load generated with `oha` on the same machine.

## The ceiling

The cheapest possible request (`GET /nope`, an empty 404 with no db work) runs at **~130,000–160,000 req/s**, varying run to run. That is the limit of HTTP on localhost with the load tool sharing the 12 cores, so no endpoint can go meaningfully faster on this machine. Every read below in that range is at the ceiling.

Tried and rejected for the ceiling: the `mimalloc` allocator (at most +5–9%, within noise, for +35% memory and a bigger binary). Removing CORS would gain roughly 4–15% on trivial requests, but browser apps need it, so it stays.

## Small collection (100 items)

Measured on an earlier build; reads were already near the ceiling.

| Metric | json-server-rs | Node json-server | Difference |
|---|---|---|---|
| `GET /posts/50` | ~104,000 req/s | ~4,600 req/s | ~22x |
| Latency p50 / p99 | 0.6 / 1.3 ms | 13.5 / 21.7 ms | ~20x lower |
| Startup to first 200 | ~46 ms | ~183 ms | ~4x faster |
| Server memory, idle | ~8 MB | ~73 MB | ~9x smaller |
| Install size | 1.7 MB single binary | 5.2 MB `node_modules` (25 packages) plus a Node runtime | no runtime needed |

## Large collection (10,000 items)

`oha -c 64` for reads, `-c 16` for writes. "Every URL unique" adds a random ignored `_r=` parameter so no request is answered from the response cache: that is the real cost of the query.

| Request | json-server-rs | Node json-server | vs Node |
|---|---|---|---|
| `GET /posts/9000` | ~167,000 req/s | ~3,400 | ~49x |
| `GET /posts?_limit=10` | ~150,000 | ~400 | ~375x |
| `GET /posts?tag=a&_limit=10`, repeated | ~167,000 | ~250 | ~670x |
| same filter, every URL unique | ~131,000 | ~250 | ~520x |
| `GET /posts?q=t99&_limit=10`, every URL unique | ~97,000 | not measured | |
| `POST /posts` | ~107,000 | ~290 | ~370x |

Memory with 10,000 items: ~17 MB loaded, ~18 MB after the filter index and search text are built.

## Mixed load (10 s)

48 connections running a filtered `GET` while 16 connections `POST` to the same collection. Every write clears the response cache, so reads go through the indexes.

| | json-server-rs | Node json-server | vs Node |
|---|---|---|---|
| Reads | ~81,000 req/s (p99 1.4 ms) | ~235 req/s (p99 607 ms) | ~345x |
| Writes | ~27,000 req/s (p99 1.5 ms) | ~6 req/s (p99 3.6 s) | ~4,500x |

At 27,000 writes a second the collection grows from 10,000 to ~280,000 items during the run; memory at the end is ~184 MB, which is that data (~0.6 KB per item), not a leak.

## How it got here (10,000 items, uncached)

| Change | Filter | `q=` search | Mixed reads / writes |
|---|---|---|---|
| First version (lost to Node on reads) | 296 | not measured | not measured |
| Id index, parallel reads, no cloning, filters parsed once | 15,500 | 4,200 | 5,800 / 1,500 |
| Batch file writes every 250 ms (was 20 ms) | | | 6,700 / 1,700 |
| Linear field lookup, reusable buffer | 25,500 | 7,300 | 6,900 / 2,100 |
| Equality index for `field=value`, kept current by writes | 122,000 | 8,800 | 79,000 / 26,500 |
| Precomputed search text, one SIMD substring search | 133,500 | 92,500 | 83,000 / 27,700 |

Also tried and rejected: making concurrent cache misses wait for one rebuild (cut mixed reads ~25%, because under steady writes nearly every read needs a fresh result and 12 cores rebuilding in parallel beat one).

## Adding relations, watch, static files and 1.0 syntax

These features cost no measurable speed. Run back to back on the same machine, the build before them and the build after scored within noise of each other (each test ranged from 4% slower to 21% faster with the new build; `/nope` and uncached `q=` were the slower ones). That machine was slower that day than for the tables above, so only the comparison counts, not the absolute numbers. Two things keep the cost off the hot path: the static-file fallback is checked only after an API 404, and the query string is parsed only when a response is not already cached. The binary grew from 1.3 MB to 1.6 MB, mostly from static file serving.

## Adding _where, regex _like, nested fields, delete cascade and custom routes

Measured against the v0.1.0 release, back to back: every test was within 6% (new build 6% slower to 2% faster), which is inside run-to-run noise on this machine. One thing did cost speed: wrapping the server for `--routes` URL rewriting made trivial requests about 30% slower (`/nope` 137k to 93k req/s), so the wrapper is added only when `--routes` is given. `DELETE` now scans every other collection for foreign keys, as json-server does; it was not benchmarked. The binary grew from 1.6 MB to 1.7 MB (regex-lite).

## Not measured

macOS and Linux. Collections above ~280,000 items. Comparison, `:ne`, `:contains`-style and `_like` filters still scan; only `field=value`, `:in` and `q=` are indexed. `_embed` on large pages, and the watcher, were not benchmarked.
