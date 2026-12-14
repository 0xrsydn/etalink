# Benchmarks

`tests/bench` measures how long a publish takes and how fast the public viewer
answers. For what publishers and visitors experience on a deployed server, see
[`EVAL.md`](EVAL.md). It exists to compare two builds of this server on one host: run it
before and after a change, and read the difference. It passes or fails nothing
and no check runs it.

```bash
nix develop .#bench --command tests/bench/run.sh                    # standard, about 8 minutes
nix develop .#bench --command tests/bench/run.sh --profile quick    # about 1 minute, noisy
nix develop .#bench --command tests/bench/run.sh --profile full     # adds an 8,000-file bundle
nix develop .#bench --command tests/bench/run.sh --compare tests/bench/baseline.json
nix develop .#bench --command python3 tests/bench/bench.py --show target/bench-results.json
```

The run builds the release binaries (or uses `ETALINK_SERVER_BIN` and
`ETALINK_BIN`), starts one server on loopback with a filesystem store in a
temporary directory, publishes synthetic bundles with the CLI, and writes
`target/bench-results.json` (`BENCH_RESULTS` overrides the path).
`--compare` prints the change of every figure against an earlier result and
marks a figure `WORSE` when it moved the wrong way by more than `--threshold`
(default 25%); `--fail-on-worse` turns that into exit code 1.

## What it measures

A bundle of N files is one page, N − 2 scripts of 2 KiB in directories of 256,
and one script of 1 MiB. The content is deterministic.

| Figure | How |
|---|---|
| `publish/N` | Wall-clock time of `etalink publish --public`, with the client's default `--transfers`. Three runs for bundles up to 500 files, one above. `publish/N-update` is one `--update` of an existing artifact. |
| `cold-read/N` | The first public request for a version after a server restart, median of five restarts. The operating system's page cache stays warm, so this is the server's own cold cost: mostly reading the inventory. |
| `read/<case>/N max` | Requests per second with 16 keep-alive connections sending as fast as the server answers, over 5 seconds, after a 1-second warm-up. |
| `read/<case>/N p50`, `p99` | Latency at a fixed request rate of half that maximum, 20,000 requests per run (2,000 for the 1 MiB file), median of three runs. The result file also holds p90, p95, p99.9, and the lowest and highest value of each across the runs. |
| `baseline/<case>` | The same files and the same procedure against `caddy file-server`. |
| `server peak RSS` | `VmHWM` of the server process. |

The cases are a small file chosen at random from a fixed sample of 200, the
root page, the 1 MiB file, and a 64 KiB range of it.

## Why the figures can be trusted, and for what

- **Latency is measured at a fixed rate.** A load generator that waits for
  each response before sending the next one sends fewer requests while the
  server is slow, and so under-reports the slow ones. `oha -q … --latency-correction`
  counts each request from the time it was due.
- **Each percentile comes from enough requests.** The p99 of a run is its 200
  slowest requests of 20,000. p99.9 is 20 requests and moves more between runs.
- **Runs are repeated** and the spread is recorded, so a change can be told
  from noise. On the recorded baseline the three p99 values of a case differ
  by a few percent.
- **The static server is the yardstick.** It makes no decision per request.
  The gap to it is what a public link costs: resolving the publication,
  reading the inventory, and the response headers.

The figures are not production latency. The load generator and the server
share one machine and the loopback interface; there is no reverse proxy, no
compression, no TLS, and no remote object store. A deployment adds all of
those. The figures of two different hosts cannot be compared, and `--compare`
says so when the hosts differ.

## Recorded baseline

`tests/bench/baseline.json` is one standard run on an 8-core Xeon E5-2673 v3
host that also ran other work. It is a reference for that host only.

| Figure | Value |
|---|---|
| Publish, 500 files | 6.5 s (13 ms per file) |
| Publish, 2,000 files | 27.3 s (13.7 ms per file) |
| Cold read, 10 / 500 / 2,000 files | 5.3 / 12.8 / 33.7 ms |
| Small file, 10-file bundle | 11,270 rps; p50 1.0 ms, p99 2.3 ms |
| Small file, 500-file bundle | 8,440 rps; p50 1.2 ms, p99 2.5 ms |
| Small file, 2,000-file bundle | 4,880 rps; p50 2.2 ms, p99 4.8 ms |
| 1 MiB file | 2,580 rps; p50 2.5 ms, p99 4.3 ms |
| 64 KiB range | 7,740 rps; p50 1.3 ms, p99 2.6 ms |
| Static server, small file | 29,680 rps; p50 1.0 ms, p99 8.2 ms |
| Static server, 1 MiB file | 7,680 rps; p50 1.4 ms, p99 3.9 ms |
| Server peak RSS | 34 MiB |

What the baseline shows:

- **Throughput falls as the bundle grows**, from 11,270 to 4,880 requests per
  second between 10 and 2,000 files. Each request still copies the version's
  inventory and scans it for the path.
- **A publish costs about 13 ms per file** whatever the bundle size. The
  client of that run sent one file at a time and the server commits two
  metadata transactions for each. The client now sends eight files at a time
  (below), and on local disk that saves little: the time goes to SQLite
  commits, which run one at a time.
- **The first request for a large version is slow**: 34 ms at 2,000 files,
  against 4 ms once its inventory is cached.
- **The 1 MiB file is served at a third of the static server's rate.** The
  cause was not investigated.

### Concurrent transfers

Two quick runs on the same host, one of the build before concurrent transfers
(`docs/API_CONTRACT.md` section 8) and one after, measured `publish/500` at
6.49 s and 6.25 s, and `publish/500-update` at 6.62 s and 5.91 s. The read
figures did not move beyond run-to-run noise. The gain is where storage is
slow. In an in-process test (not committed) that held every transfer open for
50 ms inside the server, 80 files took 5.2 s one at a time and 1.2 s eight at a
time. Against the previous server, which ran one transfer of an upload at a
time, eight at a time was no faster (8.2 s). The deployment
measured below spent about 135 ms more per file than local disk, so it should
gain more than local disk shows; how much was not measured.

The first run of this benchmark found that small responses were limited to
about 390 requests per second on a busy keep-alive connection: the server left
Nagle's algorithm enabled, so a response body waited about 40 ms for the
client to acknowledge the response head. The listener now sets `TCP_NODELAY`.

## A bounded test of a deployed server

```bash
nix develop .#bench --command tests/bench/remote.sh                      # 2, 5, 10, 20 requests per second
nix develop .#bench --command tests/bench/remote.sh --rates 5,20,40 --max-rate 40
```

`remote.sh` uses the `etalink` CLI on `PATH` with its own endpoint and
credential, so it tests the server that CLI publishes to. Run it only against
a server you operate. It is built to stay small:

- It publishes one 50-file artifact with `--temporary 1h` and deletes it when
  the run ends, even after a failure. If the delete fails, the artifact
  expires within the hour.
- It sends only `GET` requests for that artifact's files and for `/healthz`,
  never for the root page, so no view is counted.
- Each step is a fixed rate for 20 seconds. A rate above `--max-rate`
  (default 50 per second) is refused before anything is sent. The 1 MiB file
  is requested at a tenth of each rate.
- A case stops after the first step whose error share is above 1% or whose
  p99 is above 3 seconds (`--max-error-share`, `--max-p99-ms`).

`/healthz` touches no publication, metadata, or storage, so it is the floor:
the network and the proxies in front of the server. The gap between it and a
file request is the server's and the object store's share.

Read the result with the response headers it records. Behind a caching proxy
the first request for a file reads it from storage and later ones may be
answered from the proxy's cache after a revalidation, which costs the server
a link check and no storage read. The first, slowest step is then the only
one that measures storage.

### Run of 2026-11-15 against the owner's deployment

Server build `8c3494b3` (before the changes this benchmark led to), behind
Caddy and Cloudflare, files in a three-node Garage cluster. One run, from one
client host.

| Case | Rate | p50 | p95 | p99 |
|---|---|---|---|---|
| `/healthz` | 2 / 20 rps | 36 / 27 ms | 92 / 42 ms | 175 / 90 ms |
| Small file, first requests | 2 rps | 108 ms | 220 ms | 256 ms |
| Small file, revalidated | 5 / 20 rps | 39 / 30 ms | 158 / 49 ms | 189 / 91 ms |
| 1 MiB file | 1 / 2 rps | 53 / 43 ms | 299 / 96 ms | 299 / 195 ms |

No request failed. Publishing the 50 files took 7.4 seconds, 148 ms per file,
against 13 ms per file on local disk, with a client that sent one file at a
time. Cloudflare answered repeated requests
after revalidating with the origin (`cf-cache-status: REVALIDATED`), and a
deleted artifact's files were `404` at once. At 20 requests per second the
latency equals the `/healthz` floor, so this run did not approach the
server's limit and says nothing about where that limit is.
