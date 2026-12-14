# Metrics eval

`tests/eval` measures what publishers and visitors experience on a deployed
server: how long a publish takes until its link works, how fast a page
answers, how many bytes a visit costs, and how much the CDN in front of the
server serves by itself. It records one JSON document per run, so a change can
be judged by whether these figures move. It is not a load test: see
[`BENCHMARKS.md`](BENCHMARKS.md) for the benchmark of the server itself.

```bash
tests/eval/run.sh                                                    # curl only
nix develop .#browser --command tests/eval/run.sh --browser chromium # adds a real browser
tests/eval/run.sh --compare target/eval/<earlier>.json               # marks figures that moved
python3 tests/eval/eval.py --show target/eval/<run>.json
```

The run uses the `etalink` CLI on `PATH` (or `ETALINK_BIN`) with its own
endpoint and credential, so it measures the server that CLI publishes to. Run
it only against a server you operate. The credential needs `upload`,
`publish_public`, and `delete`.

- It publishes three generated workloads with `--temporary 2h` and deletes
  them when the run ends, even after a failure. If the delete fails, the
  server deletes them after two hours.
- It sends about 120 requests and loads one page twice in the browser. Page
  requests count as views of the temporary artifacts.
- A run takes about a minute. Results go to `target/eval/<UTC time>.json`
  (`EVAL_RESULTS` overrides the path). They describe one deployment from one
  machine, so they are not committed here.

## Workloads

Generated on every run with fixed seeds; no third-party files.

| Name | Files | Mode |
| --- | --- | --- |
| `small` | a page, a stylesheet, a script | sandboxed |
| `files-500` | a page, a stylesheet, 498 scripts of 2 KiB | sandboxed |
| `app` | a page that fetches `app.js` (256 KiB), `runtime.wasm` (4 MiB, compressible), `data.json` (about 0.6 MiB), and `model.onnx` (16 MiB of random weights), then marks itself ready | direct when the server enables `direct-v1` |

## Figures

| Figure | Meaning |
| --- | --- |
| `publish/<workload>` | Seconds of `etalink publish --temporary` |
| `live/<workload>` | Seconds from the start of the publish until the link serves the new page |
| `update/small`, `update-live/small` | The same for `publish --update` with one changed file |
| `ttfb/new/p50`, `p95` | Milliseconds to the first byte of the `small` page on a new connection: DNS, TCP, TLS, and the server, as a first visit has them |
| `ttfb/reused/p50`, `p95` | The same on one reused connection |
| `app/wire-bytes-first` | Bytes on the wire for the `app` files, with `Accept-Encoding: br, gzip, zstd` |
| `app/wire-bytes-repeat` | Bytes on the wire when each file is asked for again with its `ETag` |
| `app/compression-saving` | Share of the `app` bytes that compression saved |
| `app/download-seconds` | Sum of the download times of the `app` files, one after another |
| `cdn/hit-share` | Share of `app` files the CDN served from its cache on a second request (`cf-cache-status: HIT`) |
| `cdn/revalidated-share` | Share it answered after asking the server (`REVALIDATED`) |
| `browser/first/ready-ms`, `transfer-bytes` | A browser opening the `app` link until the page is ready, and the bytes it transferred |
| `browser/repeat/ready-ms`, `transfer-bytes` | The same on a reload |
| `failures` | Steps that failed; each is listed with its error code |

Smaller is better for every figure except `cdn/hit-share`,
`cdn/revalidated-share`, and `app/compression-saving`. `--compare` marks a change of more than 25% (set
with `--threshold`) as `better` or `WORSE`; it does not fail the run. A run
exits 1 when a step failed.

Page requests carry the `Sec-Fetch-Mode: navigate` and `Sec-Fetch-Dest:
document` marks and a browser `User-Agent`, so the server answers with the page
and not with the link preview page (API contract section 11.4). File requests
carry the marks of a page's own `fetch()`.

The browser uses a profile on disk, as a visitor's browser does. A fresh
Playwright context keeps its HTTP cache in memory, where Chromium does not
store a 16 MiB file, so a reload in such a context downloads the model again
and measures the test browser instead of the server.

## What the figures cannot tell

- Every figure comes from the machine that runs the eval. A visitor elsewhere
  has another route to the CDN and the server.
- The figures of two runners cannot be compared; `--compare` says so when the
  runner differs.
- Single runs move by about 10 to 25% between runs, more for p95. Compare
  several runs before reading a change of that size.
- Nothing here comes from the server: latency per route, error rates, and
  memory need a server change (issue #17).

## First run

Example run against a deployed server (behind Cloudflare and Caddy, files in Garage):

| Figure | Value |
| --- | --- |
| `publish/small`, `live/small` | 0.31 s, 0.51 s |
| `publish/files-500`, `live/files-500` | 9.9 s, 10.1 s |
| `publish/app`, `live/app` (21 MiB) | 3.5 s, 3.9 s |
| `ttfb/new/p50`, `p95` | 178 ms, 262 ms |
| `ttfb/reused/p50`, `p95` | 81 ms, 138 ms |
| `app/wire-bytes-first` | 18.2 MB of 21.8 MB |
| `cdn/hit-share`, `cdn/revalidated-share` | 0, 0.25 |
| `browser/first/ready-ms` (Chromium) | 3,944 ms, 18.2 MB |
| `browser/repeat/ready-ms` | 460 ms, 2.6 KB |

What it shows:

- The CDN caches nothing. Every file is `Cache-Control: no-cache`; Cloudflare
  revalidates `.js` with the server and passes `.wasm`, `.json`, and `.onnx`
  through (`DYNAMIC`). Every first visit is served by the server.
- Compression works where it can: Cloudflare sends text and WebAssembly with
  `zstd` (4 MiB of WebAssembly arrives as 1.2 MB). The random model cannot be
  compressed, so it is 92% of what a first visit downloads.
- A repeat visit is cheap: each file is revalidated with its `ETag` and
  answered `304`.
- A publish of 500 small files takes about 10 s, 20 ms per file, against
  13 ms per file on local disk in the benchmark.

## Cloudflare keeps the files (16 November 2026)

Two cache rules make every public file except pages eligible for Cloudflare's
cache, on the share host under `/p/` and on the direct-site domain, and keep
the server's `Cache-Control: no-cache`. Cloudflare stores each file and asks
the server on every request whether it is current, so the server answers a
small `304` instead of reading the file from Garage, and updates, withdrawals,
and deletions still apply at once. A test that fetched a file twice, then
updated or deleted its artifact, got the new content or a `404` on the next
request, on both kinds of link. Pages are left out because the root of a link
answers browsers and link preview fetchers differently.

Two runs after the change, against the last run before it:

| Figure | Before | After |
| --- | --- | --- |
| `cdn/revalidated-share` | 0.25 | 1.0 |
| `browser/first/ready-ms` | 3,944 | 3,229 and 3,662 |
| `app/download-seconds` | 2.43 | 2.58 and 2.66 |
| `ttfb/new/p50` | 176 ms | 179 and 181 ms |

From this runner the download time did not change: the runner and the server
are close, and every request still waits for the server's answer. The gain is
on the server, which no longer sends file bodies that Cloudflare holds, and
for visitors far from the server, which this eval does not measure. One run
in between measured every figure three to six times slower, including
publishes, which do not pass through Cloudflare; the next runs were normal, so
it was a passing slowdown of the server or the network.
