# Data viewer profile

Status: implemented in this build, opt-in by server configuration. This note
records the design of the `data-viewer-v1` Presentation Profile: a web bundle
that queries its own Parquet files in the browser with DuckDB-WASM. The wire
contract is in [`API_CONTRACT.md`](API_CONTRACT.md) (sections 5.1, 5.19, 8,
11.5); this note explains the decisions and the evidence. Passing tests are not
evidence that the profile is secure.

Upstream reviewed: `d27e00a6071ffbb891e317253a9497fff4f58fa5` (`main`, fetched
2026-10-17; identical to the previously reviewed head).

## 1. Outcome and boundaries

The service still hosts finished static bundles. The profile adds the minimum
needed for a browser to query bundled Parquet:

- one approved data type, `application/vnd.apache.parquet`, recognized from
  bounded byte checks;
- a different content security policy for versions that request the profile:
  `'wasm-unsafe-eval'` instead of `'unsafe-eval'`, and `worker-src blob:`
  instead of `worker-src 'none'`;
- version-specific public routes, so the page, its runtime, and its data come
  from one Artifact Version;
- the CORS response headers and the narrow preflight a range reader needs;
- an authenticated capability report, used by the CLI before it uploads a
  bundle that requires the profile.

The host never runs uploaded code or SQL. DuckDB runs in the Viewer's browser.
Out of scope: a search backend, server-side
functions, SharedArrayBuffer or threads, service workers, persistent storage,
external hosts, and long-lived caches. Parquet is not a full-text index; a
catalog can keep a chunked text index for ordinary search and load DuckDB only
for analysis. That is separate work.

## 2. Baseline observations (revalidated on `d27e00a6`)

| Brief observation | Source on `d27e00a6` | Holds |
| --- | --- | --- |
| Core Wasm version 1 is recognized and served as `application/wasm` | `etalink-server/src/media.rs` `SIGNATURES`; contract 11.3 | yes |
| Web bundles allow JSON and Wasm, not Parquet | `etalink-core/src/inventory.rs` `WEB_MEDIA_TYPES` | yes; a `PAR1` file inspects as `application/octet-stream`, which `web` refuses |
| Default sandbox: opaque origin, `worker-src 'none'` | `etalink-server/src/public.rs` `content_security_policy` | yes; it also allows `'unsafe-eval'` |
| GET/HEAD, one bounded range, ETag, conditional requests; 16 MiB range default | `etalink-server/src/download.rs`; `etalink-core/src/limits.rs` | yes; suffix ranges are supported |
| Credential-free CORS, range headers not exposed | `public.rs` `cross_origin_headers` | yes; no `Access-Control-Expose-Headers`, and `OPTIONS` is refused |
| Each stable asset request resolves the current version | `public.rs` `resolve` → `MetadataStore::resolve_publication` | yes; an artifact link can switch versions between two requests of one page |
| Strict request decoders reject unknown fields | `manifest.rs` `RawManifest`, `dto.rs` | yes; an older server refuses a new manifest member with `invalid_manifest` |
| Local versions report `0.1.0` | `Cargo.toml` `workspace.package.version` | yes |

## 3. Requirements to sources

| Requirement (brief) | Where it is implemented | Where it is tested |
| --- | --- | --- |
| 1. Capability negotiation | `GET /v1/capabilities` (`etalink-server/src/routes.rs`), `CapabilitiesResponse` (`etalink-core/src/dto.rs`), `build_identity` (`etalink-server/src/lib.rs`), `etalink capabilities` and the publish preflight (`etalink-cli/src/capabilities.rs`) | server `tests/data_viewer.rs`; cli `tests/capabilities.rs`; e2e `data_viewer`; `tests/compat` with real d27e00a6 binaries |
| 2. Typed Parquet assets | `etalink-core/src/parquet.rs`, `media.rs` (moved from the server), `inventory.rs`; footer check while streaming (`etalink-server/src/parquet_body.rs`) | core unit tables and `tests/presentation_profile.rs`; db `tests/profile.rs`; server `tests/data_viewer.rs`; e2e `data_viewer` |
| 3. Browser-readable ranges | `public.rs` (expose headers, preflight, CORS on errors) and `download.rs` (`If-Range`, `HEAD` bound) | server `tests/data_viewer.rs`; e2e `data_viewer`; browser suite |
| 4. Immutable Presentation Profile | `PresentationProfile` (`etalink-core/src/profile.rs`), migration `0008`, fingerprint, admission, configuration, delivery | core, db `tests/profile.rs`, server, `config_cli`, e2e, compat |
| 5. Version-consistent assets | version route `/p/{canonical}/_v/{versionId}/…` (`public.rs`) | server `tests/data_viewer.rs`; e2e `data_viewer`; browser update race |
| 6. CLI checks, docs | `etalink check` (`etalink-cli/src/check.rs`), `etalink capabilities`; this note; contract; configuration | cli `tests/capabilities.rs` and scanner tables; e2e |

## 4. Data flow

```text
 Publisher (CLI)                       Private listener                 SQLite / objects
 ───────────────                       ────────────────                 ────────────────
 etalink publish ./viewer --directory
   │ artifact.json requests data-viewer-v1
   ├─ GET /v1/capabilities ──────────▶ authenticate, list enabled profiles
   │   404 (older server) or profile missing → stop: unsupported, nothing reserved
   ├─ POST /v1/uploads ──────────────▶ validate manifest; profile enabled? ──▶ upload row + profile
   ├─ PUT …/files/{fileId} ──────────▶ inspect head: PAR1 → parquet; approve for (web, profile)
   │                                   stream to storage, check footer at end ─▶ object, or nothing
   └─ POST …/finalize ───────────────▶ revalidate inventory for (kind, profile) ▶ immutable version

 Viewer browser                        Public listener
 ──────────────                        ───────────────
 GET /p/{c}/ ────────────────────────▶ resolve publication → version V (profile enabled? else 503)
   ◀── 307 /p/{c}/_v/V/  (no-store)
 GET /p/{c}/_v/V/ ───────────────────▶ resolve again; V still served? else uniform 404
   ◀── index.html, CSP scope {base}/p/{c}/_v/V/, worker-src blob:, 'wasm-unsafe-eval'
 page: new Worker(blob: "importScripts('{base}/p/{c}/_v/V/vendor/worker.js')")
 worker: GET …/_v/V/vendor/duckdb-eh.wasm   (connect-src scope; compile under wasm-unsafe-eval)
 worker: HEAD / GET Range …/_v/V/data/x.parquet  (preflight OPTIONS when the range is a suffix)
   ◀── 206 Content-Range, ETag, Accept-Ranges exposed to script
 after a new version W is committed: …/_v/V/… → uniform 404; reload → 307 to …/_v/W/
```

## 5. Decisions

### 5.1 Profile identity and admission

The manifest member `presentationProfile` names one immutable profile. The only
value in this build is `"data-viewer-v1"`; it is allowed only with kind `web`.
Omitting the member keeps the default profile, so every existing manifest,
stored row, and fingerprint is unchanged. A changed policy would be a new name
(`data-viewer-v2`), never an edit of `v1`.

Server policy approves profiles: `[public] presentation_profiles =
["data-viewer-v1"]` in the configuration file. Without it no profile is
enabled. Admission (`POST /v1/uploads`) refuses an unknown value with `501
unsupported` (as for an unknown kind) and a known but disabled value with `501
unsupported`, before any reservation, quota, or idempotency record.

The profile is stored with the upload reservation and committed with the
version (migration `0008`, column `presentation_profile`, NULL meaning the
default profile). It is part of the reservation fingerprint only when present,
so a request without it keeps its older fingerprint and a replay still matches.

Delivery fails closed: a stored value this build cannot parse makes the version
unreadable (`internal`, a `503` on the public listener), and a known profile
that the configuration no longer enables answers the public viewer's plain
`503 Unavailable` for every path of that publication. The default profile is
never substituted.

### 5.2 Parquet recognition

Content inspection reads the first bytes, as for every other type. A file
starting with `PAR1` is inspected as `application/vnd.apache.parquet`. Only
`web` bundles with `data-viewer-v1` admit that type; the default `web` profile
and `media` refuse it as before, and a `file` artifact stores it as opaque
bytes without any Parquet check.

When the type is approved, the upload stream is checked while it passes to
storage, without buffering: only the last eight bytes are kept. At the end of
the transfer:

| Check | Rule | Failure |
| --- | --- | --- |
| Header | bytes 0–3 are `PAR1` | (not inspected as Parquet) |
| Encrypted footer | header or trailer magic `PARE` | `501 unsupported`, "encrypted-footer Parquet (PARE)" |
| Minimum length | at least 13 bytes: magic, one metadata byte, length, magic | `400 invalid_request` |
| Trailer magic | last four bytes are `PAR1` | `400 invalid_request` |
| Metadata length | the little-endian `u32` before the trailer is at least 1, at most file length − 12, and at most 16 MiB | `400 invalid_request` |

A failed check fails the transfer the same way as a short body: no object stays
readable, nothing is recorded, and finalize refuses the reservation. The 16 MiB
bound equals the default `maxRangeBytes`, so a reader can fetch the footer in
one range; a server whose `maxRangeBytes` is lower refuses such a range with
`413`, and the reader fails.

What recognition does not prove: `PAR1` files can still hold encrypted columns
under a plaintext footer; the host does not parse the Thrift metadata,
decompress pages, or decode values. A container that passes these checks can
still be unreadable or hostile to a reader. DuckDB then reports an error in the
page; the host is unaffected because it never parses the file. No encryption
keys or decryption service exist.

`PARE` files are refused only where Parquet is admitted; under the default
profile they were already refused as unrecognized bytes, and the error now names
them.

### 5.3 Browser policy

`data-viewer-v1` responses carry the default policy with three changes:

```text
script-src <scope> 'unsafe-inline' 'wasm-unsafe-eval'
worker-src blob:
connect-src <scope> blob: data:          (unchanged)
```

- `'wasm-unsafe-eval'` permits `WebAssembly.compile` and `instantiate`.
  JavaScript string evaluation (`eval`, `new Function`, string timers) is
  blocked. `blob:` and `data:` are also removed from `script-src`, so a
  generated `data:` or `blob:` module cannot be imported. `'unsafe-inline'`
  stays for the import map and inline bootstrap; a page can therefore still
  insert inline script elements, and, because `worker-src blob:` is allowed,
  it can build a `Blob` of any JavaScript text and run it in a worker (eval
  without DOM access). The publisher controls the page anyway, so the eval
  block is defense in depth for code that handles data, not a boundary
  against the publisher.
- `worker-src blob:`: an opaque-origin document cannot construct a worker from
  an HTTP URL (Chromium raises `SecurityError`; the URL is cross-origin to the
  opaque origin). The page creates a `blob:` worker whose only statement is
  `importScripts()` of an absolute URL inside the scope. The worker inherits the
  document's policy, so its `importScripts`, `fetch`, and XHR are confined to the
  same `<scope>`, and nested workers are again `blob:` only.
- `sandbox allow-scripts allow-downloads` is unchanged: no `allow-same-origin`,
  no storage, no service worker, no `SharedArrayBuffer` (no cross-origin
  isolation headers are sent), no forms, popups, or navigation of a framing
  page. A page opened as the top-level document can still navigate itself
  (section 7).

CSP cannot bound worker count, CPU, or memory. A page can start many workers and
exhaust the Viewer's tab; this build claims no quota for it.

### 5.4 Version routes and consistency

A data-viewer version is served under
`{base}/p/{canonical}/_v/{versionId}/{path}`. The `_` first segment is reserved
for server routes (bundle paths cannot start with `_`), so the route never
shadows a file.

Rule: a version route serves only while its publication currently serves that
version. A pinned link serves its pinned version; an artifact link serves its
newest version. Every request (GET, HEAD, range, conditional, preflight)
resolves the publication again and compares versions before reading metadata
of the file or storage. A foreign, uncommitted, historical, expired, withdrawn,
or deleted target is the uniform `404`. A `304` is produced only after this
check. The newest version is never substituted.

Stable paths of a data-viewer publication (`/p/{canonical}/` and
`/p/{canonical}/{path}`) answer `307 Temporary Redirect` to the same path under
the version route, with `Cache-Control: no-store`, so each visit re-resolves.
The link preview stub (contract 11.4) is decided first and is unchanged. The
version route never redirects except from a non-canonical spelling of the
segment to the canonical one, inside the same publication and version, so a
page never follows a redirect out of its policy scope. Uploaded HTML is never
rewritten and `base-uri 'none'` stays.

After an update: a page loaded from version A that requests a remaining chunk
receives A's bytes while A is served and the uniform `404` after the artifact
link moves to B. It never receives B's bytes, because B's files are only under
B's route. The page can reload the stable URL. Received bytes cannot be
recalled, and no immutable or long-lived cache is set: responses stay
`Cache-Control: no-cache` with the digest as `ETag`.

Default-profile publications keep their routes, policy, and successful
responses: no version route (it is `404` for them) and no redirect. Their
plain-text failures (`404`, `400`, `503`) gain the two CORS headers of section
5.5, as every public failure does; a successful response already carried them.

### 5.5 Ranges and CORS

The first browser runs found three incompatibilities between the server and a
browser range reader (DuckDB-WASM 1.32.0, DuckDB 1.4.3, in the engines of
section 7). Each was fixed in the server, narrowly, and no limit was raised.
The recording proxy's per-request log identified the causes:

| Observed | Cause | Change |
| --- | --- | --- |
| In Chromium, every range read after the first failed with `400` | Chromium's HTTP cache adds `If-Range: "<etag>"` to a range request when it holds part of the file. The browser adds it, so it needs no CORS preflight. Firefox and WebKit sent no `If-Range` | Data-viewer responses evaluate `If-Range` (RFC 9110 13.1.5): a strong tag equal to the file's honors `Range`; a weak tag, a date, or another tag ignores it and sends the whole file. Elsewhere `If-Range` stayed `400`; since 2026-11-20 every public route evaluates it and only the private download route refuses it |
| A file above 16 MiB could not be opened (`413`) | The reader opens a file with `HEAD` and `Range: bytes=0-` | On data-viewer responses a `HEAD` may describe a range above `maxRangeBytes`, because it streams nothing. Every `GET` range keeps the bound |
| A stale version read showed a network error, not `404` | Plain-text failures had no `Access-Control-Allow-Origin`, so an opaque-origin page could not read their status | Every public plain-text failure carries `Access-Control-Allow-Origin: *`. The body and status are the same for every failure, and a readable `200` already tells any origin that a URL exists |

Data-viewer responses add `Access-Control-Expose-Headers: Accept-Ranges,
Content-Range, Content-Length, ETag`. `OPTIONS` on a version route answers
`204` with `Access-Control-Allow-Origin: *`, `Access-Control-Allow-Methods:
GET, HEAD`, `Access-Control-Allow-Headers: range`, and
`Access-Control-Max-Age: 600`, only after the publication, version, and path
resolve, and only when `Access-Control-Request-Method` is `GET` or `HEAD` and
every requested header is `range`. Anything else is the uniform `404`. Public
requests stay credential-free; the private listener has no CORS headers.

Otherwise range semantics are unchanged: one range, `206` with
`Content-Range`, `416` for an unsatisfiable range, `413` for a `GET` range above
`maxRangeBytes`, `304` for a matching `If-None-Match` (after authorization), no
compression or other whole-response transformation, and a disconnect drops
the storage stream.

### 5.5a The runtime a bundle ships

The host serves only finished files, so a data viewer ships its own runtime.
The fixture in `tests/browser` shows the minimum, pinned by the `browser` dev
shell (`flake.nix`, fixed-output fetches with the npm registry's SRI digests
and a SHA-256 for the extension):

- `@duckdb/duckdb-wasm` 1.32.0: `duckdb-browser.mjs`, the single-threaded
  `duckdb-browser-eh.worker.js`, and `duckdb-eh.wasm` (34 MB).
- The signed Parquet extension for DuckDB 1.4.3 (`wasm_eh`), laid out as an
  extension repository under `ext/v1.4.3/wasm_eh/`. The `eh` build has no
  built-in Parquet reader. The page sets `custom_extension_repository` to its
  own `ext` URL, turns off auto-install and auto-load, keeps
  `allowUnsignedExtensions: false`, and runs `LOAD parquet`. Loading the side
  module needs only `'wasm-unsafe-eval'`: it exports no `EM_ASM` code, which
  is what Emscripten would `eval`.
- `apache-arrow` 17.0.0 `Arrow.es2015.min.js` (UMD), and a five-line module
  that re-exports the four members `duckdb-browser.mjs` imports
  (`Type`, `Table`, `RecordBatchReader`, `tableToIPC`), named by an inline
  import map. No bundler runs.
- `filesystem: {reliableHeadRequests: true, allowFullHTTPReads: false,
  forceFullHTTPReads: false}`. Without it this release downloads the whole
  file on first use. With it, a server that cannot answer the reader's ranges
  makes the query fail instead.
- The worker is started as a `blob:` whose only statement is
  `importScripts("<absolute URL of the worker script>")`.

Nothing is fetched from a CDN or extension repository at run time; every
request of the page and its workers goes to its own version route.

### 5.6 Capabilities

`GET /v1/capabilities` needs any valid credential (no scope) and returns the
build identity (`version`, and `revision` when the build recorded one), the
supported wire and manifest schema versions, the enabled profiles with their
kinds and data types, and the transfer limits. It names no credential,
namespace, quota, storage backend, path, or configuration source. `/healthz`
is unchanged.

The CLI asks for capabilities only when a manifest requests a profile. A `404`
with the v1 error envelope (a server that predates the route) or a missing
profile stops the command with `unsupported` (exit 3) before the reservation.
Any other failure (another status, a body without the envelope, a report with
another `schemaVersion`, no connection) stops it with that error, also before
the reservation. Capabilities are
advisory: the server enforces admission itself.

Build identity: `etalink-server` records `ETALINK_BUILD_REVISION` at compile
time when it is set; the Nix package sets it to the flake revision (or
`<rev>-dirty`). A plain `cargo build` omits `revision`.

## 6. Failure behavior

| Situation | Result |
| --- | --- |
| Manifest names an unknown profile | `501 unsupported` at validation (CLI before any request; server before reservation) |
| Profile not enabled on the server | CLI: `unsupported`, exit 3, before reservation. Direct API: `501 unsupported`, nothing reserved |
| Server without `/v1/capabilities` | CLI: `unsupported`, exit 3, nothing reserved; legacy manifests publish as before |
| Older server receives `presentationProfile` | `400 invalid_manifest` (unknown member) |
| Older CLI reads a manifest with `presentationProfile` | local `invalid_manifest`, nothing sent |
| Profile with kind `media` or `file` | `400 invalid_manifest` |
| `PAR1` file in a default `web` bundle | `501 unsupported` (outside the allowlist) |
| `PARE` file in a data-viewer bundle | `501 unsupported`, names encrypted-footer Parquet |
| Bad Parquet footer, short file, bad metadata length | `400 invalid_request`; transfer fails, nothing readable |
| Misleading `.parquet` name on non-Parquet bytes | inspected by content; refused unless its real type is allowed |
| Stored profile unknown to this build | version reads fail closed (`internal`) |
| Stored profile disabled by configuration | every public path of the publication: plain `503 Unavailable` |
| Version route for a version the publication does not serve now | uniform `404`, for every method and header |
| Malformed preflight | uniform `404` |
| Reader cannot decode a recognized file | error in the page; host unaffected |

## 7. Evidence and limits

[`TEST_STRATEGY.md`](TEST_STRATEGY.md) section 5 lists the suites and commands.
Recorded on 2026-10-17 against this build, Playwright 1.58 (Python 1.58.0,
driver 1.58.2) from the pinned nixpkgs, headless:

| Engine (Playwright build) | Checks (after the review fixes) | Runtime load | Page and worker eval | HTTP-URL worker |
| --- | --- | --- | --- | --- |
| Chromium 145.0.7632.6 (1208) | 120 of 120 | 2.2 s | blocked (EvalError) | `SecurityError` from the constructor |
| Firefox 146.0.1 (1509) | 118 of 118 (seven of them expect the known defects of section 7) | 3.8 s | blocked | refused with an `error` event |
| WebKit 26.0 (2248) | 118 of 118 | 7.7 s | blocked | refused with an `error` event |

Fixture: 120,000 synthetic rows, 40 row groups of 3,000, zstd, 681,000 bytes,
sorted by `year`, with nullable text (`status`), numbers, and text for search.
Every query result equals the native DuckDB CLI 1.5.1 on the same file. Bytes
are response-body bytes the recording proxy forwarded for the Parquet file,
measured with a fresh browser context (empty HTTP cache) and DuckDB instance
per query:

| Query | Requests | Bytes (Chromium) | Bytes (Firefox, WebKit) |
| --- | --- | --- | --- |
| `count(*)` (metadata only) | 3 | 25,640 (3.8 %) | 25,640 |
| `year = 2003`, three aggregates | 6 | 123,944 (18.2 %) | 123,944 |
| group by `jenis`, `avg`, null count | 7 | 681,000 (100 %) | 706,640 (overlapping ranges) |
| `title ILIKE '%pajak daerah 4%'` (broad text) | 7 | 681,000 (100 %) | 706,640 |
| 21,890,711-byte file, `year = 1990` | 5 | 50,839 (0.23 %) | 50,839 |

Also recorded, per engine: the stable URL lands on the version route; every
request stays inside it; a blob worker and a nested blob worker run; page,
worker, and nested worker have an opaque origin, compile WebAssembly, read
their own ranges, and cannot fetch, import, `importScripts`, or open a
WebSocket to another publication, the private listener, a sentinel standing in
for a private management path, or another host — the recording proxy and the
sentinel saw none of those requests, except the Firefox defects listed below,
which the suite counts exactly; `data:` and `blob:` modules, storage,
cookies, service workers, `SharedArrayBuffer`, and string timers are
unavailable. After version B is committed, a range for version A is the
uniform `404` and DuckDB reports an error for the row groups it had not read
yet; it never returns B's data, and a reload lands on B. A file with a
corrupted footer passes the host's container checks and fails in the reader
("don't know what type"); the page and the server stay up. The default profile
still refuses a blob worker and still allows `eval`.

The old/new matrix (`tests/compat`, 22 checks) ran the binaries of
`d27e00a6` against this build: the new CLI stops before any reservation with
an older server; the old CLI refuses a manifest with the member locally and
still inspects and downloads a data-viewer version; the new server migrates an
old data directory and serves its link unchanged; the old server refuses the
migrated directory.

What each metric excludes: proxy bytes are HTTP bodies without headers, TLS,
or compression (the server sends none), and include re-reads of overlapping
ranges. Runtime load is wall time from navigation to an open database on an
idle local machine; it is dominated by the 34 MB `duckdb-eh.wasm`, which this
server sends uncompressed (about 35 MB per first visit; later visits revalidate
with `304`). The Chromium heap figure (`JSHeapUsedSize`, about 6 MB) covers the
page's main thread only, not the worker or WebAssembly memory. Long tasks are
the page's main thread only. Every step reads its own page's list before that
page closes or navigates: the first load with the probes, each query, the
large file, the update race, version B, and the reader failure. Chromium
reported none over 50 ms in any step, and fails the suite on one over 200 ms;
a deliberate 300 ms block is the control that shows the observer records. The
other engines do not report long tasks, so they are unmeasured. No CPU,
worker, or memory quota exists.

What the evidence does not cover:

- Only the pinned DuckDB-WASM release (1.32.0, single-threaded `eh` bundle) and
  the Playwright builds named above (not the distribution browsers). Linux
  WebKit is not evidence for Safari on iOS or macOS, or for their performance.
- Large row groups: a `GET` range above `maxRangeBytes` is still `413`, so a
  column chunk the reader fetches in one range must stay below it. The tested
  files use row groups of 3,000 and 50,000 rows.
- CSP stops fetch, import, and worker requests to other publications and to the
  private listener from the document and workers, except through the Firefox
  defects listed below. It does not stop a page from
  navigating the top-level context it was opened in (the sandbox does block top
  navigation of a framed page), and it does not prevent disclosure through
  navigation of a new window by a person. Browsers do not apply CSP to WebRTC
  (ICE and STUN servers), DNS prefetch, or preconnect, so a hostile page may
  reach other hosts that way or learn local addresses; the browser suite does
  not claim otherwise.
- Engine defects the policy cannot close, recorded exactly in the suite's
  `KNOWN_ENGINE_GAPS` (a new leak fails it, and so does a fixed one):
  - Firefox 146: a `fetch(..., {keepalive: true})` from the document ignores
    `connect-src` and reaches any host, readably when that host sends CORS
    headers. A publication's files allow any origin, so a page reads another
    publication whose URL it knows (the suite reads the sentinel
    publication's file this way). This holds for default-profile pages too,
    so it predates the profile. A known public URL is no secret from the
    page's author, who can fetch it directly, but the read comes from the
    visitor's network position.
  - Firefox 146: `EventSource` in a worker ignores `connect-src`. It reaches
    any host, the private listener included, and receives the event stream
    of a host that sends CORS headers. Only data-viewer pages have workers,
    so this is new with the profile.
  - Toward the private API these are requests without a credential, and they
    carry `Origin`. The tested ones (a `keepalive` `POST /v1/artifacts` and
    an `EventSource` `GET /v1/artifacts`) get the empty `403` the private
    listener gives any request a browser marked (contract section 2.1),
    before routing or authentication; the suite checks that every request
    reaching it was refused so. The private API sends no CORS headers, so
    the page could not read an answer anyway. A hostile page can still make
    the visitor's Firefox reach the private listener on the same network,
    and read the answers of other hosts that allow any origin.
  - WebKit 26 runs a `SharedWorker` from a `blob:` URL (`worker-src blob:`
    permits it); Chromium and Firefox refuse one to an opaque origin. It is a
    worker under the same policy, so it is recorded, not refused.
- No worker-count, CPU, or memory quota exists.
- The same-origin-policy argument depends on the operator's domain layout
  (contract decision 11); that risk is unchanged.

## 8. Review guide

Suggested order and focus for a review:

1. Admission and persistence: `etalink-core/src/manifest.rs`, `profile.rs`,
   `inventory.rs`; `etalink-db` migration `0008`, `uploads.rs`,
   `fingerprint.rs`. Check that an absent member changes nothing (fingerprint
   test against the legacy encoding) and that an unknown stored value fails
   closed.
2. Upload path: `etalink-server/src/routes.rs` (`create_upload`,
   `put_upload_file`) and `parquet_body.rs`. Check that the footer check
   replaces the completing chunk, so no adapter can publish a bad object, and
   that a `file` artifact is unaffected.
3. Public delivery: `etalink-server/src/public.rs` (`try_version`,
   `served_profile`, `preflight`, `version_redirect`, the policy) and
   `download.rs` (`If-Range`, the `HEAD` bound). Check the order: publication,
   version, profile, canonical segment, path, then method. Check that nothing
   reaches storage or answers `304` before the version comparison.
4. CLI: `etalink-cli/src/capabilities.rs` (negotiation before every side
   effect), `check.rs` (advice only; never a substitute for admission).
5. Evidence: run the commands in `TEST_STRATEGY.md` section 5 and compare
   with section 7 above. Look at the probe results in the browser result file,
   not only the pass count.

### 8.1 Automated review (2026-10-17)

Each change of the stack was scanned separately by an automated reviewer
(Codex, read-only, no network). It is not an independent security review.
Confirmed findings and what changed:

- Disabling the profile left the link-preview card (`/og/…`) and the redirects
  of the stable route answering; they now call `served_profile` first and
  answer `503` (server test
  `a_profile_disabled_after_publication_fails_closed_on_every_path`).
- A path that does not decode (`%FF`) was the extractor's `400`; it is now the
  uniform `404` on stable and version routes.
- A non-ASCII `If-Range` was `400`; it is now a validator that never matches,
  so the whole file is sent. Only spaces and tabs are trimmed, on bytes, so a
  Unicode space around the right tag does not match.
- A method other than `GET`, `HEAD`, or `OPTIONS` on a non-canonical version
  route was answered with the canonical `308`; it is now the uniform `404`.
- `ProfileCapability.name` and `kinds` were this build's enums, so a newer
  server's unknown profile made the whole report unreadable; they are strings.
- `etalink check`: the resolved target of a reference is sanitized; HTML is
  tokenized (quoted `>`, comments, raw-text elements); import-map `scopes` are
  read, and prefix mappings need a file under their directory; a raw-text
  element ends only at its own end tag; attribute character references are
  decoded; resources on `http`/`https` hosts are reported; the root page is
  checked at the version root and at its own URL; a `PARE` text file is not
  reported as encrypted Parquet; `--server` compares `maxPathBytes` and
  `maxManifestBytes`. `etalink capabilities` removes an echoed credential.
- Tests: the no-reservation checks now observe a one-slot concurrency limit
  and idempotency-key reuse (server, e2e) or a recording proxy (compat); the
  uniform-404 helpers require the body; the finalize approval test reaches
  finalize; the browser suite records the private API address (with a
  control) and adds a `no-cors` probe, records requests on arrival and waits
  for them to complete before sampling bytes (failing if one never does), and
  fails when any requested browser is unavailable; the compat suite compares
  response headers case-insensitively and requires a sandbox policy on the
  old link first, and runs in the browser shell, which supplies Python.
- A third scan found that script double-escape states, semicolon-free
  numeric references, unknown named references, and percent-encoded paths
  made the check wrong, and that the reference decoder was quadratic on a
  long run of `&`. The scanner now follows the script states, decodes
  numeric references with or without `;`, notes (rather than checks) a value
  with a named reference outside its table, percent-decodes segments, and is
  linear. `etalink check` remains advice: it is not a full HTML parser, and
  admission and the page policy enforce every rule regardless.
- A fourth scan returned `MERGE`; its two low findings (numeric references
  longer than eight digits, an encoded trailing `/`) were fixed before the
  merge.
- A second scan of the fixes found that the long-task figure sampled only
  the last page. Each step now reads its own page's list, with a Chromium
  check and a control (section 7).

### 8.2 Whole-stack review (2026-10-18)

Four reviewers read `d27e00a6..eb749675` without the earlier findings: two
Codex reviews (server; core and database) and two Claude Sonnet reviews
(contract and browser policy; CLI and tests). All returned `MERGE`, with no
critical or high finding. The fixes were then reviewed across families: both
Sonnet reviewers re-checked their findings (`MERGE`), and Codex reviewed the
fixes three times (`BLOCK`, `BLOCK`, `MERGE`); its findings are part of the
list below. They are automated, so they are not the independent review this
repository requires. What changed:

- Tests: the server and e2e suites compare the whole data-viewer and default
  policies, and the base headers, on the page and the data file. Withdrawal,
  expiry (one second before and at the end), and deletion close every request
  shape on the page and the data file. A reserved, partly stored, failed, or
  fully stored update is never served on its version route. The CLI refuses to
  upload after a 401, 403, 500, non-envelope, malformed, or
  `schemaVersion: 2` capability answer, or with no server, and only a `404`
  with the `not_found` envelope means an older server (a `500` or `410`
  carrying that code was read as one; now it is an error). Every string of the
  capability report is redacted and sanitized. The log test names the version
  and a refused credential. A trailer split into one-byte chunks is checked.
  The compat listing checks need a listing.
- CLI: `check` lists at most 200 problems and 200 notes and counts the rest,
  and it prints the local findings before a failed `--server` comparison.
- Browser suite: probes for `keepalive` fetch, `EventSource`, `data:`
  workers, `importScripts` of `blob:`, popups, `SharedWorker`, `sendBeacon`,
  iframes, objects, CSS `@import` and `url()`, fonts, and form submission,
  with an unrestricted control: the same code on a page without a policy
  reaches the sentinel on the beacon, iframe, CSS `@import`, CSS `url()`,
  and form channels and receives its event stream (`object` and `font` are
  probed but not proven by the control, since not every engine requests
  them from the control's text document). The
  sentinel serves a valid stream and every `EventSource` is closed. Known
  defects are tagged by probe and depth and counted exactly. They found the
  Firefox defects in section 7. Readiness waits poll with a function, since
  Playwright's `wait_for_function` sometimes evaluates a string, which the
  policy refuses (seen once in WebKit).
- Docs: what the policy does not govern (navigation, WebRTC, DNS prefetch),
  the `blob:` worker as eval without DOM access, the CORS headers on
  default-profile failures, the 404-only capability fallback, uploads reserved
  before a profile is disabled, downgrade by restoring a copy, more than one
  `If-Range`, and the `307` of a custom preview image.

Open questions for the reviewer:

- The `HEAD` exemption and `If-Range` apply only to data-viewer responses.
  Should either become general behavior? (2026-11-20: `If-Range`, the exposed
  range headers, and the range preflight now apply to default-profile links
  too, for PMTiles maps; API contract section 11.1. The `HEAD` exemption stays
  data-viewer and direct only.)
- CORS on plain-text failures applies to every publication. The reasoning is
  in section 5.5; confirm it holds for the deployment's domain layout.
- About 35 MB of runtime per first visit. Compressing `application/wasm` and
  scripts at the reverse proxy would help; it must not compress or otherwise
  transform `206` responses or Parquet bodies.
