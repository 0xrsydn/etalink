# API contract

Status: implemented prototype contract. The B1/B2/B3 components, the C1/C2
private server and CLI, and the P1 public publication wave implement this
document. Passing tests are not evidence that the application is secure; the
service has no browser authentication, no share grants, and no
production-storage qualification. Public links are for non-sensitive content.

Normative sources: `docs/reference-design/SYSTEM_DESIGN.md` and
`docs/reference-design/SECURITY.md`. Where this
document narrows that design for the current build, the narrowing is listed
under [Unimplemented in this build](#unimplemented-in-this-build).

## 1. Conventions

| Topic | Rule |
| --- | --- |
| Transport | Private API: HTTP/1.1 on a loopback or literal tailnet address (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`). Tailscale's WireGuard tunnel supplies encryption; the service has no TLS and trusts no proxy headers. |
| Default bind | `127.0.0.1:8787` (`etalink-server --bind`). A wildcard, LAN, or public bind address is refused at startup. |
| Public viewer | Optional second listener (`--public-bind`, loopback only) behind a TLS reverse proxy; see [section 11](#11-public-viewer). |
| Content type | `application/json` for every body except file streaming and downloads. |
| Field naming | camelCase on the wire (matches `artifact.json`). Enum values are lowercase `snake_case`. |
| Unknown fields | Rejected in requests (`400 invalid_request`), ignored in responses. |
| Identifiers | `art_`/`ver_`/`upl_`/`fl_`/`cred_`/`pub_` + 32 lowercase hex characters (128 random bits). Parsing never normalizes. Only `pub_` is a capability: it is the unguessable part of a public URL. |
| Idempotency key | `Idempotency-Key` request header, 1–128 characters of `[A-Za-z0-9._~-]`. |
| Digests | `sha256:<64 lowercase hex>`; computed by the server while streaming. |
| Timestamps | Integers: seconds since the Unix epoch, UTC. |
| Error body | Always `{"schemaVersion":1,"error":{"code":"…","message":"…"}}` (`ErrorEnvelope`), except the browser refusal of section 2.1, which has no body. `message` is for humans and never contains credentials or private content. |
| Error codes | `invalid_request`, `invalid_manifest`, `invalid_path`, `limit_exceeded`, `unsupported`, `unauthorized`, `forbidden`, `not_found`, `conflict`, `unavailable`, `internal`. |

`WIRE_SCHEMA_VERSION` is `1`. A client that reads a different `schemaVersion` must
not guess at the shape of the response.

### 1.1 Error code to HTTP status

| Code | Status | Meaning |
| --- | --- | --- |
| `invalid_request` | 400 | Malformed request or unsupported field value. |
| `invalid_manifest` | 400 | Manifest failed schema/shape checks. |
| `invalid_path` | 400 | A supplied path failed canonical path rules. |
| `limit_exceeded` | 413 | A configured limit would be exceeded. |
| `unauthorized` | 401 | No valid credential. Must carry `WWW-Authenticate: Bearer`. |
| `forbidden` | 403 | Credential lacks the required scope. |
| `not_found` | 404 | Unknown, or not visible to this credential. |
| `conflict` | 409 | Idempotency reuse with different input, non-pending upload, tombstoned state. |
| `unsupported` | 501 | Feature not implemented in this build. |
| `unavailable` | 503 | Required service unavailable; no effect. Includes a metadata database that stayed busy, or whose file could not be read or written; the request may be sent again. |
| `internal` | 500 | Invariant failed; no effect. |

Rules that every route must keep:

1. Authorize before reading: credential, scope, and namespace checks precede any
   metadata read and any object read. This includes `HEAD`, range requests, and
   conditional requests.
2. No existence disclosure: a resource in another namespace, an unknown
   identifier, and a tombstoned artifact all answer `404 not_found` with the same
   body. Access failures must not disclose length, digest, or media type.
3. Restricted responses use `Cache-Control: private, no-store`. A `304` must be
   produced only after authorization succeeds.
4. No authorisation result may be cached positively; the initial service is a
   single instance and re-reads grant/version state per request.
5. Errors and logs carry identifiers, codes, and byte counts only — never
   credentials, share secrets, artifact content, or local paths.

## 2. Authentication and authorization model

### 2.1 Browser requests and foreign hosts

The private API has no browser client. Before routing, authentication, or
reading the body, the private listener answers `403` with an empty body,
`Cache-Control: private, no-store`, and `X-Content-Type-Options: nosniff`, and
no other application header, to two kinds of request.

**Foreign hosts.** A request must carry exactly one `Host` header, and it must
name an allowed authority: the address the listener is bound to, or an entry
of `[server] allowed_authorities` (`docs/CONFIGURATION.md`). A `Host` without a
port means port 80. Names compare without regard to case; IP addresses compare
by value, so `127.0.0.1:8787` and `localhost:8787` are different authorities.
A missing, repeated, malformed, or unlisted `Host` is refused, and so is an
absolute target (`GET http://host/path`) that names a different authority than
`Host`. `X-Forwarded-Host` is ignored. This stops DNS rebinding: a page that
points its own name at the listener makes same-origin requests without
`Origin`, but its `Host` is still the attacker's name. The CLI connects to a
literal address and sends it as `Host`.

**Browser marks.** A request that carries an `Origin` or a `Sec-Fetch-Site`
header is refused, whatever its value (`null`, empty, and `none` included). A
browser adds `Origin` to its CORS-mode requests (`fetch`, `EventSource`, module
scripts) and to every `POST`, but not necessarily to a `no-cors` `GET` (an
image or a classic script) or a navigation. Browsers that implement Fetch
Metadata add `Sec-Fetch-Site` only to requests for a potentially trustworthy
URL (`https`, loopback), so a plain `http://` tailnet address may get neither
header. The CLI and ordinary HTTP clients send neither. Other Fetch Metadata
headers and `Referer` alone are not refused, because some non-browser clients
send them.

The answer is the same for every path, method, and credential, `/healthz`
included, so it says nothing about routes, scopes, or resources. A request
that passes both checks is not trusted for passing: it continues to
authentication as before.

Both checks are defense in depth, not authentication. The packet still reaches
the listener, and a client that is not a browser can send any `Host` and omit
both marks; the credential remains the access control. The mark check exists
because a public page can reach this listener in an engine that skips its
policy (`docs/DATA_VIEWER.md` section 7), and a future browser client would
need its own reviewed policy. The CLI reports the empty `403` as
`unavailable`. The public listener does not refuse browsers and does not check
`Host`.

### 2.2 Credentials and scopes

- A credential is opaque and random (at least 256 bits). Only its SHA-256 digest
  is stored server-side. The prototype exchange is
  `Authorization: Bearer <secret>` over the loopback or tailnet listener.
- Credentials are provisioned out of band with `etalink-server provision`.
  There is no HTTP credential-mint route. `--secret-file` creates a new mode-0600
  file containing exactly the secret with no newline; omitting it writes only
  the secret plus one newline to stdout. Tracing and diagnostics use stderr.
  `--secret-from <path>` registers an existing secret instead (one trailing
  newline is ignored; the secret is never printed), and `--if-missing` makes
  that registration a no-op when the secret is already registered. A deployment
  tool can therefore generate one secret, hand it to the client, and register it
  at every service start. The existing credential keeps its namespace, scopes,
  and quota; rotate the secret to change them.
- `etalink-server credentials list` prints every credential: `credentialId`,
  `namespace`, `scopes`, `maxTotalBytes`, and `createdAt`, `expiresAt`, and
  `revokedAt` in Unix seconds. It never prints a secret or a digest.
  `etalink-server credentials revoke` revokes one credential, named by
  `--credential-id <id>` or by `--secret-from <path>`; the result names it,
  with `revokedAt` and `changed`. A revoked credential stays listed. Revoking
  again keeps the first time and reports `changed: false`. No match is
  `not_found` (exit 1), or a success with `changed: false` and no
  `credentialId` under `--if-present`; a malformed identifier is a usage error
  (exit 2). Neither command creates a metadata database: `list` on a data
  directory without one is a usage error. Like `provision`, both take the
  data-directory lock and so run while the listener is stopped; the listener
  refuses a revoked credential from its next start on. There is no HTTP route
  for either.
- Credentials carry a `namespace`, optional expiry, optional cumulative byte
  quota, and scopes: `upload`, `read_private`, `delete`, and `publish_public`.
  Reserved scopes `share` and `revoke` grant nothing in this build and the
  provisioning command refuses them.
- Scope rules: `upload` covers reservation, file streaming, and finalization;
  `read_private` covers inspect and download; `delete` covers tombstones;
  `publish_public` covers creating and withdrawing public links. An upload-only
  credential must not read, list, delete, or disclose anything. Grant
  `publish_public` only to clients that may make content public.
- Namespaces are matched by exact equality. No prefix, case-folding, or wildcard
  matching is permitted anywhere.
- Authentication failure (`unknown`/`expired`/`revoked` credential) → `401`.
  Insufficient scope → `403`. Cross-namespace resource → `404`.

## 3. Idempotency

- Required on `POST /v1/uploads`. A key belongs to one credential and one request
  fingerprint. Computation of the fingerprint is B2's responsibility; it must be
  deterministic for a given decoded request and include a fingerprint-format
  version.
- Replay with the same key and the same fingerprint returns the stored response
  unchanged. Replay with the same key and a different fingerprint fails with
  `409 conflict` and has no effect.
- `POST /v1/uploads/{id}/finalize` needs no key: it is naturally idempotent by
  `uploadId`. Repeating it returns the same result; it never creates a second
  version.
- `DELETE /v1/artifacts/{id}` is idempotent: repeating it returns the stored
  tombstone state with `200`.
- A lost response must never cause a retry to publish anything. Nothing in this
  wave makes an artifact public, so this is automatic — do not weaken it when
  sharing arrives.

## 4. Upload lifecycle

1. `POST /v1/uploads` — validate manifest and declared files, reserve quota,
   reserve `artifactId`/`versionId`, assign a `fileId` per declared file.
2. `PUT /v1/uploads/{uploadId}/files/{fileId}` — stream exactly the declared
   number of bytes for that file; the server computes length and SHA-256.
3. `POST /v1/uploads/{uploadId}/finalize` — require every declared file stored
   with its declared length; commit the immutable version and its inventory.
4. Private content is readable only through the inspect/download routes with
   `read_private`. There is no share grant and no share URL in this wave.

An unfinalized upload is invisible: `GET /v1/artifacts/{artifactId}` for a
reserved-but-unfinalized artifact returns `404`, and no route returns a partial
inventory.

A reservation counts against `maxConcurrentUploadsPerCredential` until it is
finalized, expires, or the client abandons it with
`DELETE /v1/uploads/{uploadId}` (section 5.4b).

PUTs of different files of one `uploadId` may run at the same time. Two PUTs of
the same `fileId` run one after the other, and finalize runs only while no PUT
of the upload is in flight: it waits for every PUT that has passed its
pending-state check, and a PUT that arrives while finalize waits runs after it
(and then fails with `409` if finalize committed). Finalize therefore cannot
commit an inventory while an already-authorized PUT later replaces bytes at the
same object key. This prototype runs one server process; cross-process
mutation coordination is not implemented.

## 5. Routes

### 5.1 `POST /v1/uploads`

Scope `upload`. Headers: `Authorization`, `Idempotency-Key` (required).

```json
{
  "manifest": {"schemaVersion": 1, "title": "Physics demo", "kind": "web", "entrypoint": "index.html"},
  "files": [{"path": "index.html", "sizeBytes": 4096}]
}
```

`201 Created` with `UploadReservation`:

```json
{
  "uploadId": "upl_…", "artifactId": "art_…", "versionId": "ver_…",
  "state": "pending", "expiresAt": 1800003600, "declaredBytes": 4096,
  "files": [{"fileId": "fl_…", "path": "index.html", "sizeBytes": 4096}]
}
```

The manifest has two optional members for link previews (section 11.4):

- `description`: text for the link preview card. It follows the rules of
  `title`: not empty, no control characters, never trimmed or rewritten. At
  most `MAX_DESCRIPTION_CHARS` = 300 characters (not bytes); an empty value or a
  control character is `400 invalid_manifest`, a longer one `413
  limit_exceeded`. Section 7 explains why this bound is not a limit.
- `previewImage`: the bundle-relative path of an image in the same upload. It
  must be a canonical bundle path (`400 invalid_path` otherwise; nothing is
  normalized) and name one of the declared files (`400 invalid_manifest`). The
  kind `file` refuses it (`400 invalid_manifest`), because every file of a
  `file` artifact is committed as `application/octet-stream`. At finalize the
  content-inspected media type of that file must be exactly `image/png` or
  `image/jpeg`; otherwise finalize fails with `400 invalid_manifest`, as it does
  for a wrong entrypoint type.

Both members are omitted from the manifest when unused, so a server that
predates them never sees them unless a client uses them. The committed values
are part of the idempotency fingerprint (section 3) and appear in
`VersionDetail` (section 5.7).

A third optional member, `presentationProfile`, requests a Presentation
Profile (sections 11.5 and 11.7). The values in this build are
`"data-viewer-v1"` and `"direct-v1"`, and
it is allowed only with kind `web` (`400 invalid_manifest` otherwise). Any other
value — another version, another case, the empty string — is `501 unsupported`,
like an unknown kind; `null` reads as absent. Absent means the default profile,
which is what every manifest without the member gets. Admission also requires
the server's configuration to enable the profile (`docs/CONFIGURATION.md`):
otherwise the request is `501 unsupported` before any reservation, quota, or
idempotency record exists. The member is omitted when unused, so a server that
predates it never sees it; such a server refuses it as an unknown member
(`400 invalid_manifest`). The committed profile is part of the idempotency
fingerprint only when present, so the fingerprint of every request without it
is unchanged, and it appears in `VersionDetail` (section 5.7).

Optional `"artifactId": "art_…"` adds the upload as the next version of an
existing artifact instead of creating one. The artifact must be live and in the
caller's namespace; otherwise the call is `404 not_found`. The kind and title
may change between versions. An artifact link (section 5.15) serves the new
version as soon as it is finalized.

Checks: manifest schema version and shape (B1), canonical paths and uniqueness
(B1), file count, per-file size, total size, manifest size, concurrency limit, and
credential quota (`413 limit_exceeded`). Declared sizes are exact.

### 5.2 `PUT /v1/uploads/{uploadId}/files/{fileId}`

Scope `upload`. Request body is the raw file bytes, streamed. `Content-Length` is
informative only; the server counts received bytes and fails when the transfer
exceeds the declared size, exceeds `maxFileBytes`, or exceeds
`maxUploadDurationSeconds`.

- `200` with `{"fileId": "fl_…", "path": "…", "sizeBytes": 4096, "sha256": "sha256:…", "storedAt": 1800000000}` (`StoredFile`), so the client can verify digest and length locally.
- Re-sending the same `fileId` replaces the stored object and is allowed only
  while the upload is `pending` (`409` afterwards).
- A client may send different files of one upload concurrently (section 4).
  Each PUT is one transfer with its own `maxUploadDurationSeconds` deadline and
  `transferIdleTimeoutSeconds`; concurrent PUTs count against no limit, since
  `maxConcurrentUploadsPerCredential` counts reservations.
- A transfer that is shorter or longer than declared, or aborted, leaves no
  readable file and releases the bytes written so far.

### 5.3 `POST /v1/uploads/{uploadId}/finalize`

Scope `upload`. Empty body. `200` with `FinalizeResponse`:

```json
{"artifactId": "art_…", "versionId": "ver_…", "accessState": "private",
 "state": "active", "fileCount": 2, "sizeBytes": 8192, "finalizedAt": 1800000100}
```

Failure cases: missing or size-mismatched files → `400 invalid_request`; expired
or aborted reservation → `409 conflict`; already finalized → the stored response
(`200`).

### 5.4 `GET /v1/uploads/{uploadId}`

Scope `upload`. `200` with `UploadStatus`: the reservation plus `storedFiles`
(`StoredFile[]`). Enables resuming an interrupted upload. Only files already fully
received appear.

### 5.4b `DELETE /v1/uploads/{uploadId}`

Scope `upload`. No body. `204` with no content: the reservation is `aborted`
and no longer counts against `maxConcurrentUploadsPerCredential`. The request
does not wait for PUTs in flight; a PUT or a finalize after it fails with
`409 conflict`. The reservation never becomes an artifact, and
`GET /v1/uploads/{uploadId}` keeps reporting it as `aborted`. Upload cleanup
(section 5.10) deletes the objects already stored, after the reservation's
original expiry.

Repeating the request succeeds (`204`). An expired reservation can be aborted.
Failure cases: an already finalized reservation → `409 conflict` (delete the
artifact instead); a reservation of another credential or namespace, or an
unknown identifier → `404 not_found`. A server that predates this route
answers `405`.

### 5.4a `GET /v1/artifacts`

Requires `read_private`. Returns `ArtifactList`: live artifacts in the caller's
namespace, most recently updated first, at most 100 (no pagination yet).

Optional query parameters narrow the listing; they combine with AND:

| Parameter | Meaning |
| --- | --- |
| `kind` | `web`, `media`, or `file` (kind of the newest version) |
| `access` | `public` (any active link) or `private`; `link` is `501 unsupported` |
| `q` | Title fragment of the newest version, 1–200 characters, ASCII case ignored; `%` and `_` match literally |
| `limit` | `1`–`100` (default `100`) |

An unknown parameter or an invalid value is `400 invalid_request`.
Authorization comes before query parsing. Each
entry has `artifactId`, `title` and `kind` of the newest version,
`accessState`, `latestVersionId`, `versionCount`, `createdAt`, `updatedAt`,
and, for a public artifact when the public listener is configured, `url` of
its most recent active publication (the artifact link when there is one) and,
when that link expires, its `expiresAt`, and `deleteAfter` when a deletion is
scheduled (section 5.17). Tombstoned artifacts and artifacts past their
scheduled deletion are not listed.

When the server counts views (section 11.6), every entry also has `views`:
`{"views":N,"visitors":N,"previews":N}` over all links the artifact ever had,
plus `lastViewedAt` once a view was counted. An artifact never opened reports
zeros. Without view counts the member is absent.

### 5.4b `GET /v1/artifacts/{artifactId}/views`

Requires `read_private`. Without view counts (section 11.6) the route is
`501 unsupported` after authorization. Otherwise `200` with `ArtifactViews`:

```json
{"artifactId":"art_…",
 "totals":{"views":12,"visitors":7,"previews":3,"lastViewedAt":1800000000},
 "days":[{"day":1799971200,"views":12,"visitors":7,"previews":3}]}
```

- `totals` cover every recorded day of every link of the artifact, including
  withdrawn and expired ones. `lastViewedAt` is absent before the first view.
- `days` lists the days with a counted open or preview, newest first, at most
  90. `day` is 00:00 UTC of that day in Unix seconds.
- `visitors` is an estimate: visitors are told apart for one link and one UTC
  day, so a person counts once per link and day. Summed over days and links
  it can count one person several times.
- An unknown, tombstoned, or other-namespace artifact, and one past its
  scheduled deletion, is `404 not_found`. A malformed identifier is `400`.

### 5.5 `GET /v1/artifacts/{artifactId}`

Scope `read_private`. `200` with `ArtifactDetail`
(`artifactId`, `title`, `kind`, `state`, `accessState`, `createdAt`,
`versionCount`, and `deleteAfter` when a deletion is scheduled). Tombstoned
artifacts and artifacts past their scheduled deletion return `404`, not a
tombstone body — the
tombstone is visible to the `DELETE` caller, and device-side bookkeeping must not
resurrect access.

### 5.6 `GET /v1/artifacts/{artifactId}/versions`

Scope `read_private`. `200` with `VersionList` (newest first, at most
`MAX_VERSIONS_PER_LISTING` = 100 entries). Pagination is deferred; clients must
not assume the list is complete.

### 5.7 `GET /v1/artifacts/{artifactId}/versions/{versionId}`

Scope `read_private`. `200` with `VersionDetail`: committed manifest fields plus
`sizeBytes` and the committed `inventory` (each entry: `fileId`, `path`,
`sizeBytes`, `sha256`, `mediaType`). The manifest fields include `description`,
`previewImage`, and `presentationProfile` when the manifest had them; each is
omitted otherwise.
Storage placement is never disclosed.

### 5.8 `GET /v1/artifacts/{artifactId}/versions/{versionId}/files/{fileId}`

Scope `read_private`. Streams the stored bytes of one inventory entry.

- `HEAD` is answered from this route with identical status and headers and no
  body.
- Headers: `Content-Type` from the inventory entry; `Content-Length`;
  `Content-Disposition: attachment` for every artifact kind (private content is
  never served inline); `ETag: "sha256:<hex>"`;
  `Cache-Control: private, no-store`; `X-Content-Type-Options: nosniff`.
- `Range: bytes=start-end` is supported for a single bounded range: `206` with
  `Content-Range`, `416` (`invalid_request`) when unsatisfiable, and
  `413 limit_exceeded` when the range exceeds `maxRangeBytes`. Multiple ranges and
  `If-Range` are rejected (`400`/`416`) rather than answered partially (the
  public viewer evaluates `If-Range`; sections 11.1 and 11.5). Never buffer a whole object to answer a range.
- Conditional requests: `If-None-Match` may produce `304` **only after**
  authorization succeeds.
- A client disconnect cancels the response stream. Credential revocation is
  checked before the request; bytes already accepted by a client cannot be
  recalled.

### 5.9 `DELETE /v1/artifacts/{artifactId}`

Scope `delete`. Commits a durable tombstone and denies every subsequent request.
`200` with `DeleteResponse` (`artifactId`, `state: "tombstoned"`, `deletedAt`).
Repeating the call returns the stored tombstone. Physical object deletion is
deferred to `etalink-server cleanup`; cleanup completion is stored separately
and never removes the tombstone. There is no scheduler, so operators must run
cleanup offline, on the same backend the listener uses (`--storage`).

### 5.10 Offline cleanup command

`etalink-server cleanup --data-dir ABSOLUTE [--limit N] [--storage filesystem|s3]`
is an offline operation on the given backend. The limit defaults to 100 and must be in `1..=1000`.
Each invocation selects no more than `N` expired/unfinalized upload candidates
and `N` tombstoned-artifact candidates, and does not loop to drain remaining
work. It derives all keys from stored version/file identifiers and uses
`ObjectStore::delete`, for which a missing key is success. A candidate's
metadata completion is recorded only after every selected key is absent. Failed
candidates remain retryable; the command continues to other candidates when
possible, prints aggregate counts only, and exits nonzero if any candidate fails.
Before selecting tombstones, each run records tombstones for at most `N`
artifacts whose scheduled deletion (section 5.17) has passed, oldest schedule
first, with the scheduled time as `deleted_at`, and withdraws their links (each
recorded at its own expiry when that came first). The same run then removes
their objects. The summary line is
`cleanup retention_tombstoned=… uploads_seen=… uploads_completed=…
tombstones_seen=… tombstones_completed=… failures=…`.
The command has no built-in scheduler; deployments run it from a timer (README,
"Scheduled cleanup"). Until it runs, an artifact past its schedule is already
denied to every reader, but its objects still occupy storage. S3
cleanup was qualified against Garage 1.3.1 (section 6.1).

### 5.10a Storage backends and migration

`--storage filesystem` (default) keeps objects in `<data-dir>/objects`.
`--storage s3` uses the bucket named by `ETALINK_S3_ENDPOINT`,
`ETALINK_S3_REGION`, `ETALINK_S3_BUCKET`, `ETALINK_S3_ACCESS_KEY_ID`, and
`ETALINK_S3_SECRET_ACCESS_KEY`; a missing or malformed variable stops startup.
Metadata stays in SQLite on local disk with either backend. The bucket must not
allow anonymous reads or website serving; every read goes through the server.

`etalink-server copy-objects --data-dir ABSOLUTE` copies every object under
`versions/` from the filesystem backend to the S3 backend, streaming bounded
ranges. An object already present in S3 is skipped only when its exact byte
count and streaming SHA-256 digest match the source; same-length corrupt
objects are recopied. Run it with the listener stopped, then start the listener
with `--storage s3`. Object keys are identical in both backends, so links and
metadata need no change.
`copy-objects --source-dir ABSOLUTE` copies from another filesystem object root,
such as an export, which is how a restore refills a bucket.

`etalink-server export-objects --target-dir ABSOLUTE` mirrors every object
under `versions/` from the S3 backend into a local filesystem object root for
backups. It copies new or different objects, skips unchanged ones (same key,
byte count, and SHA-256 digest), and removes objects that are gone from the
bucket. Digest checks use bounded range reads and add read traffic on reruns.
It needs only read access, takes no data-directory lock, and can run while the
listener serves requests.

### 5.11 Unsupported routes (fail closed)

These routes exist so that clients get an explicit `501 unsupported` instead of a
fake success, and so that a later task implements them behind a reviewed contract:

| Route | Method |
| --- | --- |
| `/v1/versions/{versionId}/shares` | `POST` |
| `/v1/shares/{shareId}` | `DELETE` |

No response ever contains a share URL or an activation ticket.

### 5.11a `GET /v1/capabilities`

Any valid credential; no scope is required, so an upload-only client can
check a bundle before it reserves anything. `401` without one. `200` with
`CapabilitiesResponse`:

```json
{"schemaVersion":1,
 "build":{"name":"etalink-server","version":"0.1.0","revision":"d27e00a6…"},
 "wireSchemaVersions":[1],"manifestSchemaVersions":[1],
 "presentationProfiles":[{"name":"data-viewer-v1","kinds":["web"],
   "dataMediaTypes":["application/vnd.apache.parquet"]}],
 "publicViewer":true,
 "limits":{"maxUploadBytes":1073741824,"maxFileBytes":1073741824,"maxFiles":512,
   "maxPathBytes":1024,"maxManifestBytes":65536,"maxRangeBytes":16777216,
   "maxUploadDurationSeconds":1800}}
```

- `build.revision` is the source revision recorded at compile time
  (`ETALINK_BUILD_REVISION`, set by the Nix package to the flake revision); it
  is omitted for a build that recorded none. `version` alone is shared by
  every local build.
- `presentationProfiles` lists only profiles the configuration enables.
  `name` and `kinds` are strings: a client ignores a profile or kind it does
  not know, and still reads the rest of the report.
- The report names no credential, namespace, quota, storage backend,
  configuration source, or local path.
- It is advisory: admission (section 5.1) enforces every rule regardless.
- A client that receives `404 not_found` is talking to a server that predates
  the route; section 8 says what the CLI does then.

### 5.12 `GET /healthz`

No credential. `200` with exactly `{"schemaVersion":1,"status":"ok"}`. Liveness
only: no limits, no version, no build, no configuration. A request with
`Origin` or `Sec-Fetch-Site` is the empty `403` of section 2.1, so a health
monitor must not send them. It says nothing about
whether private routes work.

### 5.13 `POST /v1/versions/{versionId}/publication`

Requires `publish_public`. Publishes one committed version and returns `200`
with `PublicationResponse`:

```json
{"artifactId":"art_…","versionId":"ver_…","publicationId":"pub_…",
 "accessState":"public","publishedAt":1800000000,"expiresAt":1800604800,
 "url":"https://share.example.com/p/physics-demo-pub_…/",
 "previewImageUrl":"https://share.example.com/og/pub_….png"}
```

- `previewImageUrl` is present only when the server has link previews
  configured (section 11.4; `docs/CONFIGURATION.md`), and is omitted
  otherwise. It is the `og:image` URL the public stub names for this
  publication now: the committed `previewImage` file under the link
  (`{base}/p/{canonical}/{percent-encoded path}`) when the version served has
  one with media type `image/png` or `image/jpeg`, else the generated card
  `{base}/og/{publicationId}.png`. It can change when a new version changes the
  image. It is a public URL like `url`. The same field appears in the
  responses of 5.13 and 5.15, and in repeated (idempotent) calls. The server
  reads the publication back to compute it; when that read fails (for example
  the link ended in between), the field is omitted and the request still
  succeeds, because the server cannot say which image the stub would name.

- `url` is the canonical URL (section 11.1): the slug of the title of the
  version the link was created with, then the identifier. It never changes.
- The body is optional: empty, `{}`, or `{"expiresInSeconds": N}` with
  `1 <= N <= maxPublicationExpirySeconds`. The server adds `N` to its own clock;
  the client's clock is never used. Anything else (another field, a non-object,
  `null`, zero, a negative or fractional number) is `400 invalid_request`; `N` above
  the limit or a body over 1 KiB is `413 limit_exceeded`. Authorization comes
  first, and a refused request creates and changes nothing.
- `expiresAt` (Unix seconds) is present only when the link expires. From that
  second on the link is not active: every public request is the uniform `404`
  (section 11.1) and the listing omits the link. `accessState` reads
  `private` unless another active link still serves the version (for example
  an artifact link serving the version a pinned link expired on). Nothing is
  deleted; see section 5.9 for deletion.
- Idempotent: while the version has an active publication, the call returns
  it. With `expiresInSeconds`, its expiry is replaced, extending or shortening
  the same URL; without it, the expiry is unchanged. Removing an expiry takes a
  withdrawal and a new link.
- Publishing after an expiry creates a new `pub_…` identifier, as after a
  withdrawal. The expired publication is recorded as withdrawn at its expiry.
- A version that is unknown, uncommitted, in another namespace, or whose
  artifact is tombstoned is `404 not_found`.
- Without a configured public listener the call is `501 unsupported` after
  authorization and creates nothing, so a client never receives a URL that
  nothing serves.

### 5.14 `DELETE /v1/versions/{versionId}/publication`

Requires `publish_public`. Withdraws the active publication and returns `204`.
Idempotent: a version without an active publication also returns `204`. The next
public request for the withdrawn URL is `404`. Publishing again creates a new
`pub_…` identifier; a withdrawn URL never works again. Deleting the artifact
(`DELETE /v1/artifacts/{artifactId}`) withdraws every publication in the same
transaction.

### 5.15 `POST /v1/artifacts/{artifactId}/publication`

Requires `publish_public`. The optional body and the expiry rules are those of
section 5.13; uploading a new version never changes the link's expiry. Creates
the **artifact link**: a
publication that always serves the newest committed version, so uploading a new
version (section 5.1, `artifactId`) keeps the URL. Returns `200` with
`PublicationResponse` (including `previewImageUrl` as in section 5.13) and
`"followsLatest": true`; `versionId` is the version
it serves now. Idempotent while the link is active. At most one artifact link
is active per artifact. Version links (5.13) are independent of it. Without a
configured public listener the call is `501 unsupported` and creates nothing.
The slug is fixed when the link is created: a later version with another
title keeps the same `url`. A new slug takes a withdrawal and a new link.

### 5.16 `DELETE /v1/artifacts/{artifactId}/publication`

Requires `publish_public`. Withdraws **every** active publication of the
artifact: its artifact link and all pinned version links. Idempotent `204`.

### 5.17 `PUT /v1/artifacts/{artifactId}/retention`

Requires `delete`. Schedules the artifact's deletion and returns `200` with
`RetentionResponse`:

```json
{"artifactId":"art_…","deleteAfter":1802592000}
```

- The body is exactly `{"deleteInSeconds": N}` with
  `1 <= N <= 315360000` (3650 days, a fixed bound). The server adds `N` to its
  own clock. Anything else (missing or other fields, a non-object, `null`,
  zero, a negative or fractional number) is `400 invalid_request`; `N` above
  the bound or a body over 1 KiB is `413 limit_exceeded`. Authentication and
  scope come first; a refused request changes nothing.
- A new schedule replaces any earlier one, earlier or later.
- From `deleteAfter` on, the artifact is deleted for every caller exactly as a
  tombstoned one is: private reads, the listing, downloads, publication,
  updates (a pending update can no longer finalize: `409 conflict`, judged
  once the write lock is held, so an update that waited for the lock past the
  deletion is refused), and retention changes are `404`; every public link is
  the uniform `404` (section 11.1). This is judged against the store clock at
  read time, with no job. Its committed bytes stop counting against the
  uploading credential's quota on the same second, as after an explicit
  deletion. As for a tombstoned artifact, the uploading
  credential can still read its own reservation (`GET /v1/uploads/{id}`) and
  replay its reservation request, but every write to that reservation fails. `etalink-server cleanup` later records the tombstone and removes the
  objects (section 5.10).
- Unknown, other-namespace, tombstoned, and past-schedule artifacts are `404`.
- Uploading new versions does not change the schedule.

### 5.18 `DELETE /v1/artifacts/{artifactId}/retention`

Requires `delete`. No request body. Cancels a schedule that has not passed and
returns `200` with `RetentionResponse` without `deleteAfter`. Idempotent when
no deletion is scheduled. A schedule that has passed cannot be cancelled: the
artifact is already deleted (`404`).

`accessState` on artifact, version, and listing reads is `public` while an
active publication serves it: a pinned link on that version, or the artifact
link when the version is the newest. Otherwise it is `private`.

## 6. Ownership and storage rules

- Every artifact, version, upload, and file belongs to exactly one namespace.
  Every read and write is scoped to the principal's namespace.
- Versions and inventories are immutable after finalization. A change to any file
  creates a new version.
- Object keys are server-generated: `versions/{versionId}/{fileId}`
  (`ObjectKey::for_version_file`). A client path, URL, or manifest value must
  never become a storage key.
- Authorization is not part of `ObjectStore`. The server authorizes every request
  before calling any `ObjectStore` method, including `head` and range reads.

- Every process using a data directory — listener, provisioning, and cleanup —
  acquires the same non-blocking exclusive advisory lock before opening SQLite
  or object storage. Contention fails explicitly; the OS releases ownership on
  process exit/crash. `.etalink-server.lock` persists but contains no PID or
  secret and its existence alone does not block restart. Symlinks, non-regular
  files, unsafe permissions, and lock failures are refused.
- The filesystem backend is single-writer. The lock is held for the full
  listener, provisioning transaction, or cleanup operation.

### 6.1 `ObjectStore` (`etalink-store`)

Every write is bounded by both the caller's `ObjectExpectation` (exact byte
length and optional expected SHA-256) and the adapter's configured limits.
`Content-Length` is never the only limit. Storage-native ETags and multipart
part tags are selectors, not integrity evidence; adapters compute length and
SHA-256 while streaming and return them in `StoredObject`.

| Method | Contract |
| --- | --- |
| `put(key, body, expected)` | Streams exactly the expected bytes. Overrun or configured-limit overrun fails; early end or digest mismatch fails; no failure or cancelled request leaves a readable object or staging file. |
| `get_range(key, range)` | Yields exactly the bounded range or fails; never truncates silently or reads the whole object. |
| `head(key)` | Returns length only, never a storage-native validator. |
| `delete(key)` | Deleting a missing object succeeds. |
| `create_multipart(key)` | Returns an opaque identifier valid only for `key`. |
| `upload_part(key, upload, part, body, expected)` | One-based part numbers; the same streaming bounds and integrity checks as `put`; retrying a part replaces it while open. |
| `complete_multipart(key, upload, parts, expected)` | Verifies the assembled length and optional digest before any final object is readable. |
| `abort_multipart(key, upload)` | Aborting an unknown upload succeeds. |
| `list(prefix, startAfter, limit)` | Returns one ascending page with an exclusive cursor and retains at most one page plus one matching entry; traversal work may scan the prefix. |
| `list_multipart_uploads(prefix, startAfter, limit)` | Pages open uploads in key order with a provider-defined `next_cursor` (or `None` at the end). Reuse that cursor unchanged; the upload marker need not equal the last listed identifier. Expiry policy remains above the adapter. |

The filesystem adapter keeps its staging guard armed through a synchronous local
rename and disarms it only after success; publication has no cancellation point
that can outlive the caller. S3 multipart list cursors preserve the provider's
physical key and upload marker rather than deriving them from listed uploads.

Adapter-level `cleanup` tracks object and multipart scan completion separately
in `CleanupCursor`. A continuation does not restart a completed scan while the
other listing still has pages; examined targets and skip counts are not repeated.
The cursor becomes `None` only after both scans finish. Start a fresh scan
without a cursor to discover new entries or retry per-target failures.

The filesystem adapter is covered by local tests. The S3 adapter stages
multipart completion under a non-readable temporary key and copies to the final
key only after verification. It is qualified against **Garage 1.3.1** (single
node, path-style, SigV4) and **Cloudflare R2** (2026-10-01, private Standard
bucket in APAC, default jurisdiction, region `auto`) by
`crates/etalink-store/tests/s3_live.rs`: put in four sizes with digest
verification, head, full and partial range reads, paginated listing, overwrite,
short-body rejection, idempotent delete, and multipart complete and abort.
The R2 run also covered same-key multipart pagination with provider continuation markers.
A server end-to-end run on Garage covered
migration with `copy-objects`, serving a migrated link, a 9 MB upload with range
reads, and S3 cleanup of a tombstoned artifact. The SDK's default request and
response checksums apply only where an operation requires them: the adapter
computes its own SHA-256, and the defaults need sized bodies and `aws-chunked`
trailers. On R2, `init` and `storage check` passed. A scratch server migration
copied and verified six filesystem objects, then skipped all six on the offline
`--switch` pass. After restart on R2, the same public URL and private download
returned matching bytes; single-range public requests returned the expected
`206` bodies. Other R2 jurisdictions and production deployment were not exercised.

### 6.2 `MetadataStore` (`etalink-db`)

- Exposes authenticate, begin/get upload, prepare stored file, record stored
  file, finalize, get artifact/version, list versions, tombstone, upload cleanup,
  and tombstone cleanup policy/completion APIs. Methods taking a `Principal`
  enforce namespace scoping and report foreign resources as `not_found`.
- `record_stored_file` receives the media type approved by the server from
  bounded content inspection, never from the path, extension, or client input.
  `application/octet-stream` is accepted for `kind: file`; other types must pass
  the artifact kind's B1 allowlist, which for `kind: web` includes the model and
  archive types of section 11.3. Finalization revalidates the complete
  inventory and entrypoint before committing.
- `prepare_stored_file` approves the same media type and clears any progress a
  previous transfer of that file recorded, in one transaction with the
  authorization, namespace, pending, expiry, tombstone, and declared-file checks.
  A type outside the kind's allowlist is refused and changes nothing, so a
  refused replacement leaves the previous record and object untouched.
- A credential's optional `max_total_bytes` covers declared bytes in pending
  reservations plus committed bytes in live, non-tombstoned versions. Admission
  and quota accounting happen in one SQLite transaction.
- Stored files use their reserved version key before finalization.
  `cleanup_eligible` reports every reserved `fileId` for expired uncommitted
  uploads until `mark_upload_aborted` records completed cleanup, including an
  object written before its progress record committed.

- `tombstone_cleanup_eligible(limit)` returns at most `limit` tombstoned artifact
  candidates, including every committed `(versionId, fileId)` pair. Cleanup
  derives keys only with `ObjectKey::for_version_file`. The durable
  `cleanup_completed_at` marker is written only after all such objects are
  absent; the tombstone and immutable metadata remain intact.
- Within one server process, PUT and finalize take the same bounded lock stripe
  for an `uploadId`. This prevents a finalized inventory from describing bytes
  that an in-flight replacement subsequently overwrites.
- A replacement clears the file's recorded progress — after the checks and media
  approval above — before it publishes the new object, and records the new
  length, digest, and type after the publication. A rejected, failed, cancelled,
  or lost transfer therefore leaves the reservation incomplete and finalization
  refuses it, instead of committing the replaced digest and type against bytes
  that are no longer there. This is ordering within one process, not database or
  filesystem atomicity: a crash between the clear and the record fails closed.

## 7. Limits

Configured, positive, and validated at startup; invalid configuration prevents
startup rather than activating permissive defaults. Defaults and absolute
ceilings (`Limits::conservative_defaults`, `Limits::ABSOLUTE_CEILING`):

| Limit | Default | Ceiling |
| --- | --- | --- |
| `maxUploadBytes` | 1 GiB | 1 TiB |
| `maxFileBytes` | 1 GiB | 1 TiB |
| `maxFiles` | 512 | 65536 |
| `maxPathBytes` | 1024 | 4096 |
| `maxManifestBytes` | 64 KiB | 16 MiB |
| `maxTitleChars` | 200 | 4096 |
| `maxEntrypointBytes` | 512 | 4096 |
| `uploadExpirySeconds` | 3600 | 7 days |
| `maxUploadDurationSeconds` | 1800 | 1 day |
| `maxConcurrentUploadsPerCredential` | 4 | 64 |
| `maxRangeBytes` | 16 MiB | 1 GiB |
| `maxPublicationExpirySeconds` | 365 days | 3650 days |
| `requestHeadTimeoutSeconds` | 30 | 600 |
| `transferIdleTimeoutSeconds` | 60 | 3600 |

The Parquet footer bound (section 11.3) is likewise a fixed constant
(`etalink_core::parquet::MAX_FOOTER_BYTES`, 16 MiB), not a limit.

Defaults are provisional; staging records final values. Lowering a limit later is
always allowed. The limits come from one of three places, in this order: a
limits file named by `--limits`; else the configuration file, through either
`server.limits` (the path of a limits file) or a `[limits]` table, never both;
else the defaults. A limits file must name every limit: a file written before
`maxPublicationExpirySeconds`, `requestHeadTimeoutSeconds`, or
`transferIdleTimeoutSeconds` existed stops startup until the field is added. A
`[limits]` table names only the limits it changes, in snake case
(`max_files`); every other limit keeps its default, so a limit added later
never stops a server whose table predates it. The table is validated like a
file, and an error names the table key (`limits.max_range_bytes must not
exceed limits.max_file_bytes`). A configuration file that sets both
`server.limits` and `[limits]` stops startup even when `--limits` is given. `maxPublicationExpirySeconds` bounds a requested expiry only; links
published without one never expire.

The bound on `description` is the fixed constant `MAX_DESCRIPTION_CHARS` = 300
characters in `etalink-core`, not a limit in this table. A limits file must
name every limit, so a new limit would stop every deployed server whose file
predates it (as for the three limits above). The bound is small and has a
fixed meaning: the card draws a few lines of description (two by default, at
most eight), and platforms truncate longer text anyway. An operator cannot raise or lower it.

### 7.1 Time limits

Both listeners apply the same limits to every connection.

| Client behavior | Limit | Result |
| --- | --- | --- |
| Sends no request, or a request head that does not complete | `requestHeadTimeoutSeconds`, counted from the accept or from the end of the previous response | The connection is closed without a response |
| Keeps a connection open after a response | `requestHeadTimeoutSeconds` | The connection is closed |
| Sends the head of a request with a JSON body, or of a request that must have no body, and not the body | `requestHeadTimeoutSeconds` | `413 limit_exceeded` |
| Stops sending an upload | `transferIdleTimeoutSeconds` since the last chunk | `413 limit_exceeded`; the file is not recorded |
| Sends an upload too slowly | `maxUploadDurationSeconds` for the whole transfer | `413 limit_exceeded`; the file is not recorded |
| Stops reading a response | `transferIdleTimeoutSeconds` with no byte accepted | The connection is closed and the storage stream is released |

The head limit covers the whole head, so a client that sends one byte at a time
is cut off at the same moment as one that sends nothing. The response limit
measures a stall, not a rate: a client that keeps reading, however slowly, is
not disconnected. The server does not cap the number of open connections; a
reverse proxy or the network path must do that.

## 8. CLI surface

The `etalink` client accepts only a literal loopback or tailnet HTTP endpoint
(`127.0.0.0/8`, `::1`, `100.64.0.0/10`, `fd7a:115c:a1e0::/48`), configured by
`--endpoint` or `ETALINK_ENDPOINT`; the default is `http://127.0.0.1:8787`. This
build has no TLS and refuses hostnames (including MagicDNS names), other
addresses, URL paths, queries, and fragments. The HTTP client disables redirects
and all ambient proxy configuration, so inherited `HTTP_PROXY`/`ALL_PROXY`
settings cannot select the transport peer.

The bearer secret comes from `ETALINK_TOKEN` or `--token-file <path>`. A token
file must be a non-symlink regular file with no group/other permissions. The
secret is never accepted as a command-line value or printed.

| Command | Behaviour in this build |
| --- | --- |
| `etalink version [--json]` | Prints the client version and `apiSchemaVersion`. |
| `etalink publish <path> [--directory] [--manifest <path>] [--title <text>] [--description <text>] [--preview-image <bundle-path>] [--kind web\|media\|file] [--visibility private\|public] [--public] [--update <artifactId>] [--expires-in <duration>] [--delete-after <duration>] [--temporary <duration>] [--trial <duration>] [--transfers <n>] [--mode sandboxed\|direct]` | Validates local inputs, creates and fills an upload, finalizes it, and returns `artifactId`, `versionId`, and `accessState`. `--update` adds the upload as a new version of that artifact. With `--public` (or `--visibility public`) it then creates or reuses the artifact link and adds the checked `url`; `--expires-in` (as for `make-public`) sets or replaces its expiry and requires `--public`. `--delete-after` schedules the artifact's deletion (section 5.17; needs `delete`), with or without `--public`. For a new artifact the schedule is set after the upload commits and before any link; for `--update` it is set before the upload starts, since an existing artifact link would serve the new version as soon as it commits. Either way a credential without `delete` fails before anything new becomes public (with `--update`, before anything is uploaded). When the schedule request fails, the client reads the artifact back and reports the schedule actually in force, or that it could not check, since a request may be applied before its response is lost; for `--update` a schedule set before a later upload failure stays in force. `--temporary D` is `--public --expires-in D --delete-after D` and conflicts with those flags and `--visibility`. `--trial D` publishes a trial copy to review before going live; see below the table. The result adds `deleteAfter`; an update reports the artifact's existing schedule, or `deleteAfterUnknown: true` when it cannot read it (for example without `read_private`). A link that would expire after the deletion earns a note (it stops when the artifact is deleted). An update without `--public` reports the existing artifact link when there is one. If publishing fails, the version stays committed. A new artifact stays private; an update is already served by an existing artifact link, if there is one, and the client names that link (unchanged by the failed request) or reports the state as unknown when it cannot check. An update without `--public` reads the listing and then the version; a link that another client creates between the two reads can be reported for the wrong version. `--description` and `--preview-image` set the `description` and `previewImage` members of a generated manifest (section 5.1). They behave like `--title`: next to `--manifest` or an `artifact.json` in the directory root they fail with `invalid_request` (exit 4), and the manifest file carries the members instead. `--preview-image` names a path inside the upload, as it appears in the bundle. Before the first request the client checks the description rules, that the path is one of the selected files, that the kind is not `file`, and that the local file starts with the PNG signature or the JPEG start-of-image marker (`invalid_manifest`, `invalid_path`, or `limit_exceeded`, exit 4); the server still inspects the committed content. An image over 1 MiB earns a sanitized note, not an error, because some platforms ignore large preview images. When the server returns `previewImageUrl` for the public link, the result adds it (JSON and text) only if it passes the check of `url` (`https`, or `http` on a loopback host, no user information) and also has the origin (scheme, host, port) of the checked `url`, no query or fragment, and one of two paths: exactly `/og/{publicationId}.png` for this publication, or the path of `url` (`/p/{segment}/`) followed by a non-empty relative path without empty, `.`, or `..` segments (also when percent-encoded). Any other value is left out with a sanitized note that never contains it, and the command still succeeds. A server without link previews returns none, so the field is absent. `publish --update` without `--public` reports the existing link `url` only: it does not read the publication, so it never reports `previewImageUrl`; run `make-public` to see it. Directories require `--directory`. Without `artifact.json` or `--manifest`, the client generates a manifest: kind `web` with entrypoint `index.html` when the root holds it, else kind `file`; the title defaults to the directory name. A `media` directory still needs `artifact.json`. Repository layouts also require `--allow-repository-layout`. `--mode direct` sets `presentationProfile: "direct-v1"` in a generated manifest (section 11.7) and `--mode sandboxed` sets none; without the flag the `ETALINK_MODE` variable decides, and without both the mode is `sandboxed`. Any other name fails with `invalid_request` (exit 4). Next to a supplied manifest the flag fails like `--title`, and the variable is ignored. |
| `etalink make-public <artifactId> [--version <versionId>] [--expires-in <duration>]` | Creates or reuses the artifact link (follows the newest version) and prints its checked `url`, and `previewImageUrl` when the server returned one and it passes the check described for `publish`. With `--version`, creates a link pinned to that version. `--expires-in` (`30m`, `12h`, `7d`, `2w`: one positive count and one unit of `s`/`m`/`h`/`d`/`w`) sets or replaces the expiry and prints `expiresAt`; a response without `expiresAt` is reported as a failure, because the link would be public without an end. |
| `etalink make-private <artifactId> [--version <versionId>]` | Withdraws every link of the artifact. With `--version`, withdraws only that version's pinned link. |
| `etalink retain <artifactId> (--delete-after <duration> \| --keep)` | Schedules (section 5.17) or cancels (5.18) the artifact's deletion and prints `deleteAfter`. Needs the `delete` scope. Exactly one of the two flags. |
| `etalink list [--kind web\|media\|file] [--title TEXT] [--public\|--private] [--limit N]` | Lists live artifacts, newest first, with checked public URLs; filters map to the query parameters of `GET /v1/artifacts` and are validated before the request. Titles are sanitized for the terminal. |
| `etalink inspect <artifactId>` | Returns committed private artifact metadata, including `deleteAfter` when a deletion is scheduled. |
| `etalink views <artifactId>` | Prints the view counts of the artifact's public links (section 5.4b): totals, then one line per day. A server without view counts answers `unsupported` (exit 3); a server that predates the route answers `not_found`. `etalink list` adds a counts line to a public or previously opened artifact when the server includes `views`. |
| `etalink download <artifactId> --output <path> [--force]` | Streams the newest committed version through directory handles pinned below the explicit destination. Symlink/path swaps are refused. Without `--force`, final publication atomically refuses an existing or concurrently created path; `--force` intentionally replaces it. |
| `etalink capabilities` | Prints `GET /v1/capabilities` (section 5.11a). Server text is sanitized for the terminal. A server that predates the route is `unsupported` (exit 3). |
| `etalink check <path> [--directory] [--allow-repository-layout] [--manifest <path>] [--title …] [--kind …] [--description …] [--preview-image …] [--mode …] [--server]` | Checks a bundle without uploading it, through the same selection and manifest validation as `publish` and the content inspection the server runs on upload. Reports the requested profile and its kinds and data types; every file with its inspected media type and whether the kind and profile accept it (a type only a profile accepts names the profile), and, when the public viewer serves it under another type (a `.js`, `.mjs`, or `.css` file recorded as `text/plain`, section 11.3), that type as `servedMediaType` (text: `app.js text/plain (served as text/javascript)`); the Parquet container checks (section 11.3); the entrypoint and preview-image type rules; `src`, `href`, and import-map references (`imports` and every mapping in `scopes`) in HTML files that name no bundle file or leave the bundle, and resources (`src`, `<link href>`, import-map values) on an `http`/`https` host, which the published page's policy blocks; the file count and total size. HTML files are scanned up to their first 64 MiB; a note names a larger one. HTML is tokenized: quoted attribute values, comments, and the content of `script`, `style`, `textarea`, `title`, `xmp`, and `noscript` (up to that element's own end tag; for `script`, following the HTML escaped and double-escaped script states) are not read as markup. Numeric character references in attribute values are decoded with or without `;`, and a short table of named ones (`amp`, `lt`, `gt`, `quot`, `apos`, `sol`, `period`, `colon`, `num`, `lowbar`); a value with any other named reference is reported as a note, not checked. Path segments are percent-decoded, as the server decodes them before lookup. The scanner is linear in the scanned bytes. An import-map prefix mapping (a key ending in `/`) needs some file under its target directory. The page the version root serves (the entrypoint, else the only file) is checked at both places a browser loads it: the version root and its own URL. A text file that starts with `PARE` is not reported as encrypted Parquet unless its content is refused anyway, as on the server. `--server` also reads the capability report and compares the profile, the file count, the total and per-file sizes, each path's length (`maxPathBytes`), and the manifest as sent (`maxManifestBytes`). Server-supplied and bundle-supplied text is sanitized for the terminal, and the credential is removed from the capability report if a server echoes it. The report always notes that static checks cannot see URLs that scripts compute at run time. A report with problems is printed and the command then fails with `invalid_request` (exit 4). Without `--server` it needs no credential or endpoint. |
| `etalink delete <artifactId>...` | Tombstones one or more artifacts. Every identifier is checked before the first deletion, and repeats are deleted once. One identifier prints the tombstone; several print `{"deleted": [...]}`. If a deletion fails, the ones already deleted are reported before the error. |
| `etalink mcp [--root <dir>]... [--allow publish-public\|delete]...` | Serves the commands above (not `download` or `version`) as Model Context Protocol tools over stdio for one local client; [`docs/MCP.md`](MCP.md) is the full description. It adds no route, wire field, or scope: each tool call runs the same code as its command, with the same endpoint and credential rules; the credential is read on every call. Stdout carries only JSON-RPC messages; stderr carries a log of method and tool names, outcomes, and error codes, never a secret, a public URL, or a local path without `--verbose`. `--root` names the directories that tool paths must lie in: a path must be absolute, in normal form, inside a root, and reach its target without a symbolic link (`openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`), and every handle selection opens must be that object, or the call fails with `invalid_path` before any request. Without a root, `etalink_check` and `etalink_publish` are not offered. `--allow publish-public` offers `etalink_make_public` and public links from `etalink_publish`; `--allow delete` offers `etalink_delete`, `etalink_retain`, and scheduled deletion. Without them those requests fail with `forbidden` before any request; with them the credential's scopes still decide. A tool result carries the command's `--json` report (or its error envelope, with any partial report under `report`) as `structuredContent`, plus `notices`, the warnings and notes the CLI writes to stderr. A cancelled publish releases its reservation. Protocol revisions `2025-11-25` and `2025-06-18` (`initialize`) are served; `server/discover` is answered `-32601`. An unusable root stops the server with exit code 4; `--json` with `mcp` is a usage error (exit 2). |
| `etalink setup <agent>... [--project] [--force] [--dry-run]`, `etalink setup --print` | Installs the Etalink agent skill, one `SKILL.md` compiled into the binary, for each named agent: `antigravity` (alias `agy`; `~/.gemini/config/skills`), `claude` (`$CLAUDE_CONFIG_DIR/skills`, else `~/.claude/skills`), `codex` (`~/.agents/skills`), and `pi` (`$PI_CODING_AGENT_DIR/skills`, else `~/.pi/agent/skills`), each under `etalink/SKILL.md`. `--project` uses `./.agents/skills` (for `antigravity` and `codex`), `./.claude/skills`, and `./.pi/skills` in the current directory instead. pi also reads the `.agents/skills` directory of the same scope, and under `--project` `antigravity` and `codex` share `./.agents/skills`, so an agent whose `.agents/skills` copy was already handled earlier in the same run (or, for `pi`, already exists on disk) is reported `covered` and nothing is written for it. Agents are installed in the order `antigravity`, `claude`, `codex`, `pi`, once each (`agy` deduplicates with `antigravity` and reports `antigravity`). Each agent reports one outcome: `installed`, `unchanged` (the file is this version), `kept` (a different file, or a symbolic link, exists and is left alone), `replaced` (`--force` replaced it), or `covered`. `--dry-run` reports the same outcomes and writes nothing. The agent's directory and its `skills` directory may be symbolic links and are created when absent; the `etalink` directory is opened without following a link (a link there fails with `invalid_path`, also with `--force`), and the file is created exclusively under a temporary name in it and renamed into place, replacing nothing without `--force`. With `--force` a `SKILL.md` that is a link is itself replaced; its target is not written. The result is `{"skill", "scope": "user"|"project", "dryRun", "agents": [{"agent", "outcome", "path"}]}`, where `path` writes the home directory as `~` and a project path as `./…`; a failure reports the agents done before it. No agent name, or `--print` with an agent or another `setup` flag, is a usage error (exit 2); an unknown agent, a relative or missing `HOME`, or a relative relocation variable is `invalid_request` (exit 4) without echoing the value; a directory or file that cannot be used is `invalid_path` (exit 4), naming the agent and, under `--verbose`, the path. `--print` writes the skill to stdout and nothing else; `--json` with it is a usage error. `setup` reads no credential, makes no request, changes no agent setting, and is not offered by `etalink mcp`. |

`publish` with a manifest that has `presentationProfile` reads
`GET /v1/capabilities` right after the credential is loaded and before anything
with a side effect (including the `--update` deletion schedule). A server that
answers `404` there (it predates the route) or does not list the profile stops
the command with `unsupported`, exit `3`, and nothing is reserved. A manifest
without the member makes no extra request, so it publishes to an older server
exactly as before. An older client refuses a manifest with the member locally
(`invalid_manifest`), since it does not know it.

The client checks a bundle against the default limits of section 7 before the
first request, with one exception: `maxFiles`, which an operator may raise.
Locally the client accepts up to 8192 files, a bound of its own
(`MAX_CLIENT_FILES`), not the server's ceiling: the upload reservation and the
version detail list every file, the client buffers a response before decoding
it, and it accepts up to about 21 MiB for those two responses (1 MiB for every
other JSON response). A directory with more files is `limit_exceeded`, exit
`4`, before any request, on `publish`, `check`, and `download`, whatever the
server allows. Up to that bound the client reads and digests every file
before it asks the server, so the refusal of a large bundle by a server with a
lower limit comes after the walk.

`publish` reads `GET /v1/capabilities` when the manifest has a
`presentationProfile` or the bundle has more files than the default (512), in
one request, after the credential is loaded and before anything with a side
effect. Whenever it has the report, it stops with `limit_exceeded`, exit `4`,
when the bundle has more files than the server's `maxFiles`; nothing is
reserved. A server that answers `404` with the `not_found` envelope there is
held to the default; any other failure of that request fails the command. A
bundle within the default and without a profile makes no extra request, so a
server whose operator lowered `maxFiles` below the default refuses it at
admission instead. `check` without `--server` adds a note for a bundle above
the default, since it cannot know the server's limit; with `--server` a count
above the server's `maxFiles`, or above the default on a server that predates
the route, is a problem. Every other limit keeps its default in the client, so
a server with a raised `maxPathBytes` or `maxManifestBytes` is still held to
the default by this client.

`publish` sends up to `--transfers` files at the same time (1 to 16; default
8, or `ETALINK_TRANSFERS` when set; another value is a usage error, exit `2`).
Each file goes through the same checks as with one transfer: the bytes sent
must hash to the digest taken at selection, the server's length and digest must
match them, and the file must be unchanged afterwards. The first failure ends
the transfers in flight, starts no other, and the upload is never finalized;
there is no automatic retry. The client then abandons the reservation
(section 5.4b) so that it stops counting against the credential's concurrent
uploads; the outcome of that request never changes the reported failure.
`SIGINT` or `SIGTERM` between the reservation request and the end of
finalization does the same: the client abandons the reservation, prints one
line to stderr that says whether it was released, prints no JSON, and exits
with `130` or `143`. If the signal arrives before the reservation was
answered, the client repeats that request with the same `Idempotency-Key` to
learn the `uploadId`. A client that is killed (`SIGKILL`) or loses its
connection releases nothing; its reservation expires. `--transfers 1` sends the files one after another
in declaration order. A server that predates concurrent transfers runs them one
at a time, so the publish still succeeds there, only no faster.

Raising `maxFiles` has costs on the server that grow with the file count, but
no longer faster than it. A file transfer reads one reservation row and one
file row, so each transfer costs the same whatever the bundle holds, and an
upload takes time in proportion to its file count. Concurrent transfers hide
the object store's latency, but the server still commits two metadata
transactions for each file and SQLite commits them one at a time, so a bundle
of thousands of small files is still slow to publish; an upload that outlasts
`uploadExpirySeconds` fails at finalize after everything was sent.
A committed inventory never changes, so the metadata store keeps recently
read ones in memory (32 MiB at most, least recently used evicted first). The
query that decides whether a version may be read at all still runs on every
request; only the file rows are reused. A public request still copies the
inventory and finds its path by a linear scan. A bundle without an entrypoint
or `index.html` gets a generated index that lists every file, and the link
preview stub lists every file URL. Raise the limit to what bundles need, not
to the ceiling.

`tests/bench` measures publish time and public read latency by bundle size;
its method, its limits, and one recorded run are in
[`BENCHMARKS.md`](BENCHMARKS.md).

`publish --trial D` publishes the input as a **trial copy**: a separate new
artifact with a public link that expires, and a deletion scheduled, after `D`,
by the same requests in the same order as `--temporary D` on a new artifact
(so it needs `publish_public` and `delete`, and a credential without `delete`
fails before anything is public). It is meant to be added to the command that
would go live. `--public` is accepted; `--update`, `--expires-in` (with or
without `--public`), and `--delete-after` are accepted and not applied, with a
note that names them once the local checks have passed. The artifact `--update` names is checked for form and
then appears in no request, so its versions, link, expiry, and schedule do not
change; it need not exist. The result adds `trial: true` and, with `--update`,
`trialOf`. `--trial` conflicts with `--temporary`, `--share`, and
`--visibility` (a usage error, exit `2`; a trial copy is always public, so a
stated visibility would either repeat or contradict it). Going live is the
same command without `--trial`, which uploads the files again.

A trial that fails after its upload commits leaves the copy behind, private:
when the deletion cannot be scheduled (a credential without `delete`) the
copy has no schedule and no link, and when the link cannot be created (a
credential without `publish_public`, or a duration above
`maxPublicationExpirySeconds`) it has a schedule and no link. Nothing is
public in either case. The note printed in text mode names the copy and says
that it remains; with `--json` only the error envelope is printed, so the
copy is found with `etalink list`. A credential without `delete` cannot
remove it, and its bytes count against that credential's quota until someone
deletes it.

A trial copy is served by the same server, with the same content inspection
and the same policy, under another URL: its link has its own identifier, so
the policy scope differs, and a bundle that names its own live URL absolutely
does not behave the same there. Its title, slug, and link preview are those
of the real publish, it is as public as any link until it expires, and its
bytes count against the credential's quota until the deletion passes. This
is a client convenience: the server has no staged version, and `publish
--update` still goes live the moment it commits.

`--share` or `--visibility link` fails locally with `unsupported`, exit `3`,
before any request. The client prints a public URL only when the server's
response names the requested version and the URL is `https` (or `http` on a
loopback host) without user information. Exit codes: `0` success, `1`
internal error, `2` usage error, `3` unsupported, `4` request rejected
(`invalid_request`, `invalid_manifest`, `invalid_path`, `limit_exceeded`,
`unauthorized`, `forbidden`, `not_found`, `conflict`, or `unavailable`). A
`publish` that `SIGINT` or `SIGTERM` stops after it asked for its reservation
exits with `130` or `143`.

With `--json`, a success is one JSON object on stdout and an error uses the
shared envelope on stderr; usage failures also use that envelope and never echo
argument values. Sanitized warnings and notes may precede an error on stderr.
Local paths appear in diagnostics only with `--verbose`.

## 9. Unimplemented in this build

The following remain explicitly outside the local prototype:

- Share grants, per-viewer links, browser sessions, activation tickets, a
  separate content domain, TLS termination inside the service, and Cloudflare
  delivery. The share-grant routes return `501 unsupported`; matching CLI flags
  fail before a request.
- Cleanup scheduling. The metadata and object-store cleanup primitives exist and
  are tested, but no background scheduler invokes them.
- Multi-process mutation coordination. The exclusive data-directory lock
  rejects a second listener, provisioning process, or cleanup process instead
  of coordinating concurrent writers.
- Qualification against S3 services other than Garage 1.3.1 and Cloudflare R2,
  and against R2 jurisdictions other than the default.
- URL imports, executing uploads, builds supplied by uploaders, screenshots, and
  transcoding. The generated link preview card (section 11.4) is not a
  screenshot: it is drawn from the title and description text alone and never
  renders, parses, or executes upload content.

No response in this build returns a share URL or an activation ticket. A public
URL appears only in a `PublicationResponse`.

## 10. Recorded implementation decisions

1. `versionId` is reserved at `POST /v1/uploads` and committed at finalize.
2. Declared file sizes are exact; `PUT` must deliver exactly that many bytes.
3. `PUT` of the same `fileId` may replace a stored file while the upload is
   `pending` (retry path), and is a conflict afterwards.
4. `finalize` relies on idempotency by `uploadId` instead of the
   `Idempotency-Key` header.
5. `PUT` file success returns `200` with `StoredFile` (not `204`).
6. Tombstoned artifacts answer `404` on read routes and `200` with the tombstone
   on repeated `DELETE`.
7. Timestamps are Unix seconds; no date library is used.
8. Identifier format is `prefix_` + 32 lowercase hex characters; identifiers
   are not credentials.
9. `etalink-core` owns structural and B1 bundle-policy validation; the server
   supplies content-inspected media types and `etalink-db` revalidates the
   committed inventory.
10. Implemented dependencies include SQLx/SQLite, AWS SDK for S3, SHA-256,
    reqwest without TLS features, safe `rustix` filesystem operations, and,
    for link previews in `etalink-server`, `ab_glyph` (glyph outlines), `png`
    (card encoding and template decoding), and `sha2` (card cache keys and entity
    tags), with the DejaVu Sans fonts bundled under
    `crates/etalink-server/assets/fonts/` (licence in the `LICENSE` file there)
    as the default faces of the card. The
    CLI disables redirects and proxies and cannot send a credential anywhere
    except literal loopback or tailnet HTTP.
11. Public links use one sandboxed content origin on the operator's own domain
    instead of a separate registered domain per version. Section 11 records the
    isolation this provides and the risk the Owner accepted.
12. Public URLs put a slug of the title the link was created with before the
    identifier, so a link is readable where it is pasted. The slug is
    decoration and grants nothing; other spellings redirect. It is frozen per
    link, not updated on retitle: a changing prefix would break pages left
    open (relative module imports resolve against the redirected URL, outside
    the page's content security policy scope) and the promise that an artifact
    link keeps its URL. The URL therefore
    shows the title to anyone who sees the link, before it is opened: treat the
    title of a public artifact as public too.
13. Publication expiry is enforced at read time against the store clock, so a
    link stops on its expiry second without a background job. The unique
    indexes on active publications cannot use the clock, so every write that
    touches an artifact's publications first records its expired rows as
    withdrawn at their expiry, judged by the store clock once the write lock
    is held, so a request that waited for the lock cannot revive a link that
    reads already stopped serving. Expiry ends the link only: downloaded copies,
    caches outside this server, and backups are unaffected, and storage is
    freed only by deletion and cleanup.
14. Link expiry and scheduled deletion are separate on purpose. Expiry belongs
    to a link, is reversible, and needs `publish_public`; a scheduled deletion
    belongs to the artifact, is final once it passes, and needs `delete`, so a
    credential that may publish cannot destroy data by setting an expiry. The
    CLI composes them (`--temporary D` sets both) and schedules the deletion
    before creating a link, and for an update before uploading (an existing
    artifact link serves a new version as soon as it commits), so a
    credential without `delete` fails before anything new becomes public. A passed schedule is enforced at read time; the
    offline `cleanup` turns it into a tombstone and frees the storage.
15. Link previews are opt-in by configuration (`[public.link_preview]`, see
    `docs/CONFIGURATION.md`). Without the table nothing changes: crawlers get
    the normal page and `/og/…` is `404`. `etalink-server storage check` validates
    the table like startup. Their design choices are:
    - The stub is chosen by `User-Agent`. That is a convenience for crawlers
      and not a security boundary: anyone can send any `User-Agent`, and the
      stub discloses only what the card is meant to show (title, description,
      image), which anyone holding the link can see anyway. Access to the
      entrypoint and files never depends on the header.
    - The card and the stub show the title and description of the version the
      link serves now (`version.title`), not the title frozen in the URL slug
      (decision 12). A new version therefore changes the card, while the URL
      stays.
    - The generated card is drawn from the title, the description, and the
      operator's style and template only. It never reads, renders, or executes
      upload bytes, so it adds no screenshot, transcoding, or build step.
    - The description and the preview image of a public artifact are public,
      like the title (decision 12): they are shown before anyone opens the
      link. Unfurl crawlers receive the capability URL when someone pastes it,
      and platforms cache cards, so the card of a withdrawn or expired link can
      linger on a platform after this server answers `404`. Treat both fields as
      public and non-sensitive.
    - Search indexing stays blocked: `X-Robots-Tag` on every response and a
      robots meta tag in the stub. A search crawler gets the stub, not the
      artifact, when its name holds `bot`, `crawler`, or `spider`.
16. The `data-viewer-v1` Presentation Profile (section 11.5;
    `docs/DATA_VIEWER.md`) is opt-in by configuration and immutable by name.
    It adds one data type (Parquet, recognized from bounded byte checks, never
    decoded on the host), a policy that permits WebAssembly compilation and
    `blob:` workers without JavaScript string evaluation, version routes that
    serve only the version the publication serves now, and the narrow CORS and
    range behavior a browser reader needs. A version keeps the profile it was
    committed with; a profile the configuration no longer enables makes its
    publications answer `503`, and the default policy is never substituted.
17. A `web` bundle admits SVG images (section 11.3). The earlier build refused
    them because SVG can carry script and a viewer can open the file as a
    document. Under decision 11 that reasoning no longer holds a refusal: an
    HTML file of the same bundle already runs script at the same URL prefix,
    inside the sandbox, so an SVG document can do nothing a page of its
    publication cannot. The file is still served with a policy of its own
    that runs no script and requests no subresource, so opening it directly does less
    than opening a page. The type is recognized from the root element, never
    from a path; generic XML stays refused; and the entrypoint, preview image,
    and `media` rules do not admit it.
17. The `direct-v1` Presentation Profile (section 11.7;
    `docs/DIRECT_SITES.md`) is opt-in by configuration and needs a site base.
    Its versions are served without the sandbox, each publication from a host
    of its own inside a separate site domain, and never from the share origin.
    The `Host` header selects the site routes or the share routes before any
    route is matched. The origin belongs to the publication, not the version,
    so an update keeps stored data; this and the permission for service
    workers differ from the reference design by the Owner's decision.

## 11. Public viewer

`etalink-server --public-bind 127.0.0.1:8788 --public-base-url https://share.example.com`
starts a second listener that serves published versions only. It binds
loopback, trusts no forwarded headers (the one exception, a visitor address
header that only view counts read, is in section 11.6), needs no credential,
and shares no route with the private API. A TLS reverse proxy (Caddy) forwards the public hostname
to it.

### 11.1 Routes

A publication is named by one path segment, `{segment}`:
`{slug}-{publicationId}`, or the bare `{publicationId}`. The **canonical**
segment uses the slug of the title of the version the link was created with
(for an artifact link, the newest version at creation; later titles do not
change it): ASCII
letters and digits lowercased, apostrophes dropped, every other run of
characters (including non-ASCII letters) one hyphen, no leading or trailing
hyphen, at most 60 bytes. A title without an ASCII letter or digit has no slug,
and its canonical segment is the bare identifier.

The slug selects nothing; only the identifier is the capability. A segment is
well formed when its slug is empty or equals its own slug, and its identifier
parses strictly. The segment is parsed as sent, before percent-decoding.

| Route | Result |
| --- | --- |
| `GET/HEAD /p/{segment}` | `308` to `/p/{canonical}/`, keeping the query. |
| `GET/HEAD /p/{segment}/…` with a non-canonical, well-formed segment | `308` to the same path and query under `/p/{canonical}/`. The rest of the path is copied as sent. This covers bare identifiers and slugs of other titles. |
| `GET/HEAD /p/{canonical}/` | The committed entrypoint; else the only file; else `index.html`; else a generated, escaped file listing. |
| `GET/HEAD /p/{canonical}/{path}` | The file with that exact committed path. A path ending in `/` names its `index.html`. Single `Range` and `If-None-Match` work as on the private download route; `If-Range` is evaluated (range reads, below). |
| `OPTIONS /p/{canonical}/` and `/p/{canonical}/{path}` of a default-profile version | The range preflight (range reads, below). |
| `GET/HEAD/OPTIONS /p/{canonical}/_v/{versionId}/` and `…/_v/{versionId}/{path}` | Version route of a `data-viewer-v1` version (section 11.5). `404` for any other version or profile. |
| `GET/HEAD /p/{canonical}/` and `/p/{canonical}/{path}` of a `direct-v1` version | `307` to the same path on the publication's site origin (section 11.7). No file is served here. |
| `GET/HEAD /healthz` | `200 ok`. Any other method is the uniform `404` below. |
| anything else | `404` |

With a site base configured, these routes answer only a request whose `Host`
is outside the site domain. A host inside it gets the site routes of section
11.7 and none of the above.

Redirects carry `Access-Control-Allow-Origin: *` and
`Cross-Origin-Resource-Policy: cross-origin` like the files themselves, so a
sandboxed page opened under another spelling (for example a bare identifier)
can still load its files. A
redirect is sent only after the identifier resolves to an active
publication, so a malformed segment, an unknown or withdrawn identifier, and a
tombstoned artifact all get the uniform `404` below, never a `Location`. An
expired publication counts as withdrawn here.

**Range reads.** A sandboxed page has an opaque origin, so its fetches of its
own files are cross-origin, and a fetch that sets `Range` asks a CORS
preflight first. A range reader (a PMTiles map, DuckDB-WASM) also needs to
read the range headers, and Chromium's HTTP cache adds `If-Range` to a range
request when it holds part of the file. For a default-profile version
(`data-viewer-v1` differs only in serving under its version route, section
11.5):

- Every file response adds `Access-Control-Expose-Headers: Accept-Ranges,
  Content-Range, Content-Length, ETag`. These disclose nothing the bytes do
  not.
- `OPTIONS` on the root or a file answers `204` with
  `Access-Control-Allow-Origin: *`, `Access-Control-Allow-Methods: GET, HEAD`,
  `Access-Control-Allow-Headers: range` (when requested), and
  `Access-Control-Max-Age: 600`. It resolves the publication, the canonical
  segment (else `308`), and the path first, like a `GET`, and it answers only
  when `Access-Control-Request-Method` is `GET` or `HEAD` and no request header
  other than `Range` is asked for. Anything else is the uniform `404`, which a
  browser treats as a failed preflight. A cached preflight grants nothing by
  itself: every request is authorized again. `OPTIONS` on the stable paths of
  a `data-viewer-v1` or `direct-v1` version is `404` (their pages read their
  files under the version route or on the site origin).
- `If-Range` with a strong entity tag equal to the file's honors `Range`, and
  any other value (a weak tag, a date, a different tag, or bytes that are not
  ASCII; only spaces and tabs around the value are trimmed) makes the server
  ignore `Range` and send the whole file (RFC 9110 section 13.1.5). More than
  one `If-Range` header is `400`. A `HEAD` keeps the `maxRangeBytes` bound.

Any other method (`POST`, `PUT`, `DELETE`, `PATCH`, …) on `/p/…` is the
uniform `404` below, with no `Allow` header.

Every failure — malformed or unknown identifier, withdrawn or expired
publication, tombstoned artifact, artifact past its scheduled deletion, unknown path — is the same plain-text
`404 Not found`, including for `HEAD`, `Range`, and `If-None-Match`. The server
never logs a publication identifier. Plain-text failures (`404`, `416`, `413`,
`503`) carry `Access-Control-Allow-Origin: *` and
`Cross-Origin-Resource-Policy: cross-origin`, so a sandboxed page that reads its
own files sees the status instead of a network error; the answer is the same
for every failure, so this discloses nothing.

### 11.2 Browser isolation

Every response carries the following, except that the response for an SVG
image carries the stricter policy of section 11.3:

```text
Content-Security-Policy: sandbox allow-scripts allow-downloads;
  default-src 'none';
  script-src <scope> 'unsafe-inline' 'unsafe-eval' blob: data:;
  style-src <scope> 'unsafe-inline' blob: data:;
  img-src <scope> blob: data:;  media-src <scope> blob: data:;
  font-src <scope> data:;  connect-src <scope> blob: data:;
  worker-src 'none'; frame-src 'none'; object-src 'none';
  form-action 'none'; base-uri 'none'; frame-ancestors 'none'
X-Content-Type-Options: nosniff
Referrer-Policy: no-referrer
Cache-Control: no-cache            (ETag = content digest)
Access-Control-Allow-Origin: *
X-Robots-Tag: noindex, nofollow, noarchive
```

`<scope>` is `{base}/p/{canonical}/`. Because `sandbox` omits
`allow-same-origin`, the browser gives the page an opaque origin. Observed in
headless Chromium 147: `self.origin` is `null`; `document.cookie` and
`localStorage` throw; `fetch` to the private API and to external hosts is
blocked; the page's own classic scripts, module scripts, and JSON load.

The page cannot read cookies or responses of other services on the same
registrable domain, and the policy refuses its requests for another
publication's files and to third-party hosts. Engine defects make exceptions:
Firefox 146 sends a document's `keepalive` fetch to any host and lets the page
read the answer when the host allows any origin, which a publication's public
files do, so a page there can read another publication whose URL it knows
(`docs/DATA_VIEWER.md` section 7). It can still show misleading content, and
anyone with the URL can read it. Use public links for non-sensitive content only.
Downloaded copies cannot be recalled.

**No browser storage, by design.** A page has no `localStorage`,
`sessionStorage`, IndexedDB, cookies, or service worker, so it cannot remember
anything between visits. This is a boundary, not a missing feature: every
publication is served from the one origin of `base`, and browser storage
belongs to an origin, not to a path. Adding `allow-same-origin` would give
every publication the storage, and the cookies, of every other publication on
that origin, and the fetch directives do not govern storage. The server offers
no key-value store either: it would be a write path from anonymous visitors
into a service that serves finished files only. A page can keep state in its
own URL fragment or query, which a visitor can bookmark and share, follow the
system color scheme with `prefers-color-scheme` instead of storing a choice,
and offer a download. Storage per publication needs an origin per
publication on a separate content domain, which is the open content-domain
decision of `docs/reference-design/ROADMAP.md` section 2.

### 11.3 Served media types

The committed media type is served, with `; charset=utf-8` on text types. One
correction exists: a file committed as `text/plain` (content inspection cannot
tell scripts and plain stylesheets from text) is served as `text/javascript`
when its path ends in `.js` or `.mjs`, and as `text/css` when it ends in `.css`
(the extension compared without regard to case). No other type is derived from
a path, and text is never served as HTML.

Content inspection records text as `text/html` only when, after a byte-order
mark and whitespace, it opens with `<` and its first 4096 bytes hold `<!doctype
html`, a comment (`<!--`), or one of the tags `html`, `head`, `body`, `script`,
`style`, `title`, `iframe`, `h1`, `div`, `font`, `table`, `a`, `b`, `br`, or
`p` (a `<`, the name, then a space, tab, line break, form feed, `/`, `>`, or
the end of the inspected bytes), in any case. A page that opens with `<meta>`
or `<link>` before its `<title>` is HTML; a script, JSON document, or
stylesheet that holds markup in a string or a comment opens with code and
keeps its other type (`text/plain`, `application/json`, `text/css`), so a
`.js` file is served as a script. Text that opens with anything but `<` is
never HTML. Before 2026-11-20 any of those markers anywhere in the inspected
bytes made text HTML; a file committed then keeps its recorded type until it
is uploaded again. The
committed inventory is unchanged. `application/octet-stream` (every `file`
artifact) and the model and archive types below are served as an attachment;
everything else is `inline`.

A `web` bundle may hold model weights and archives for its pages to fetch, so
a page can run a machine-learning model in the browser. Content inspection
names them from their leading bytes, whatever their path:

| Leading bytes | Recorded type |
| --- | --- |
| `PK 03 04` (a zip local file header: `.zip`, `.npz`, PyTorch, Keras, MediaPipe `.task`, Python wheels) | `application/zip` |
| `93 "NUMPY"` and a major version from 1 to 3 | `application/x-npy` |
| `"GGUF"` and a little-endian u32 version from 1 to 255 | `application/x-gguf` |
| a little-endian u32 below 65536, then `"TFL3"` | `application/x-tflite` |
| a little-endian u32 below 65536, then `"ORTM"` (ONNX Runtime format) | `application/x-ort` |
| a little-endian u64 from 2 to 100000000, then `{` and `"`, `}`, or a space | `application/x-safetensors` |
| `08`, a byte from 1 to 127, then one of `12 1a 22 28 32 3a 42` (an ONNX `ModelProto` as exporters write it) | `application/x-onnx` |
| `"PMTiles"` then `03` (a PMTiles version 3 tile archive, which a map library reads by range) | `application/vnd.pmtiles` |

A text file that opens with the same letters stays text. Only `web` admits
these types, in every profile; `media` refuses them (`501`), a `file` artifact
stores them as `application/octet-stream`, and none is ever an entrypoint or a
`previewImage`. Each is served under its recorded type, with `nosniff` and
`Content-Disposition: attachment`, under the policy of the page's profile, so
a browser opening one downloads it and only a script of the same publication
reads it. Inspection proves the leading bytes only: a zip archive may hold any
file, and a file named as a model may be anything after its first bytes. The
type says what a file claims to be; its serving keeps it inert. Raw weight
shards without a signature (TensorFlow.js and WebLLM `.bin` files) stay
`application/octet-stream` and are refused, as do loose Mapbox Vector Tile and
glyph `.pbf` files (protobuf without a signature); a map bundles its tiles in
a PMTiles archive.

A file whose leading bytes are `PAR1` followed by binary content is inspected
as `application/vnd.apache.parquet` (text that starts with `PAR1` stays text).
Only a `web` bundle with the `data-viewer-v1` profile admits that type;
elsewhere it is refused as before (`501`), and a `file` artifact stores it as
opaque bytes without any Parquet check. When the type is approved, the upload
stream is checked as it passes to storage, keeping only its last eight bytes:
the file must have at least 13 bytes, end with `PAR1`, and carry a
little-endian footer length of at least 1, at most the file length minus 12,
and at most 16 MiB. A failure is `400 invalid_request`, an encrypted-footer
file (`PARE`) is `501 unsupported`, and either fails the transfer like a short
body: nothing stays readable or recorded. These checks do not prove the file is
readable: the host never parses the metadata, decompresses a page, or decodes
a value, and a `PAR1` file can still have encrypted columns. A reader reports
such failures in the browser.

A `web` bundle may hold SVG images. Content inspection records a text file as
`image/svg+xml` when it is an XML document whose first element is `svg`,
whatever its path. Before that element it accepts one XML declaration, then
comments, and at most one `<!DOCTYPE svg …>` without an internal subset
(quoted identifiers are read as literals, so a `>` or `[` inside one neither
ends the declaration nor opens a subset); the element name is exactly `<svg`.
Anything else keeps the type the other rules give it. A document that starts
with an XML declaration and has another processing instruction (such as
`<?xml-stylesheet`), a DOCTYPE that declares entities, a prefixed root
(`<svg:svg`), or a declaration that does not end inside the 4096 inspected
bytes is `application/xml`, and is refused. A document whose leading comment
does not end inside those bytes is `text/html`, as before this rule existed,
because the HTML test matches a comment: such an SVG file is served as a page
under the page policy, and `check` adds a note for a file named `.svg` that
was not inspected as SVG. The SVG rule therefore narrows what an image can do;
it is not what keeps a hostile bundle contained, which is the sandbox of
section 11.2. The rule runs before the HTML test, so an SVG image that holds `<title>`, `<style>`, or `<a>` is an image
and not a page; an HTML fragment whose first element is `<svg` is therefore
recorded as an image too. An SVG image is never a `web` entrypoint, a
`previewImage` (PNG or JPEG only), or a `media` file.

The server does not parse the image or look for script in it. A page shows it
through `<img>` or CSS, where a browser runs no script and loads nothing for
it. Opened at its own URL it is a document, so its response carries a policy
of its own, in every profile, in place of the one in section 11.2:

```text
Content-Security-Policy: sandbox; default-src 'none';
  style-src 'unsafe-inline'; img-src data:; font-src data:;
  form-action 'none'; base-uri 'none'; frame-ancestors 'none'
```

`sandbox` has no `allow-scripts` and no source names the publication or any
other host, so the document runs no script and requests no script, style,
image, font, or other subresource from the network, including the other files
of its own publication; inline styles and `data:` images and fonts still
draw. As for a page (below), the policy does not govern every channel: a
viewer who follows a link in the document leaves it, and a browser may still
act on a redirect or a connection hint written in the markup. Each of these
is also open to an HTML page of the same publication. The other headers of
section 11.2 are unchanged. Observed in the Playwright builds of Chromium,
Firefox, and WebKit (`tests/browser`): a page shows the file as an image, and
the file opened directly requests neither its external image nor anything its
script would fetch, and its script does not navigate the document, while the
same file served without a policy does all of these. Other ways a page can use an
SVG file (`<use href>` to an external file, `<object>`, `<iframe>`) are not
tested, and `object-src` and `frame-src` refuse the last two.

A `web` bundle may hold WebAssembly modules. Content inspection records a file
that opens with the module magic and version 1 (`00 61 73 6d 01 00 00 00`) as
`application/wasm`, whatever its path; a component or another version stays
`application/octet-stream` and is refused. A module is never an entrypoint and
is not an approved `media` type. It is served as `application/wasm` with no
parameters, which `WebAssembly.instantiateStreaming()` requires, under the same
policy as every other file: `'unsafe-eval'` in `script-src` permits compilation
and `connect-src <scope>` permits the fetch. Workers stay blocked
(`worker-src 'none'`), so a threaded build does not run; the opaque origin has
no storage, so a page keeps state only by offering a download; and the
policy confines the page's fetches, scripts, styles, images, media, fonts, and
workers to its own publication. CSP does not govern every channel: a page can
still navigate its own top-level context to another URL, and a browser may
let it reach other hosts through WebRTC (ICE and STUN), DNS prefetch, or
preconnect. The public viewer is therefore not a confinement for hostile
publications against the visitor's network. In Chromium 145 and WebKit 26
the policy keeps a page from reaching other publications and the private API.
Firefox 146 does not apply it to a document's `keepalive` fetch or to a
data-viewer worker's `EventSource`: both reach any host, the private listener
included, and read the answer of a host that allows any origin, which
another publication's files do and the private API does not
(`docs/DATA_VIEWER.md` section 7). Those requests carry `Origin`, so the
private listener refuses them before routing (section 2.1).

### 11.4 Link previews

Optional. Enabled by the `[public.link_preview]` table of the server
configuration (`docs/CONFIGURATION.md`); the table needs the public listener.
Without it, none of the following applies and every response is exactly as
described in sections 11.1 to 11.3.

**Stub.** `GET` or `HEAD /p/{canonical}/` (the root only, after the canonical
redirect rule) answers a short server-written HTML page, called the stub, in
place of the usual response when one of the following rules selects it. The
rules run in order. The first rule that applies decides:

- **Rule 1.** The request is a browser navigation: its `Sec-Fetch-Mode` is
  `navigate` or `nested-navigate`, or its `Sec-Fetch-Dest` is `document`,
  `iframe`, `frame`, `embed`, `object`, or `fencedframe` (ASCII
  case-insensitive, surrounding whitespace ignored). The request gets the usual
  response. Current browsers and in-app web views send these values when a
  person opens the address. A browser too old to send them is judged by the
  rules below.
- **Rule 2.** The `User-Agent` contains one of `slackbot`, `twitterbot`,
  `facebookexternalhit`, `facebot`, `discordbot`, `whatsapp`, `telegrambot`,
  `linkedinbot`, `mastodon`, `bluesky`, `pleroma`, `akkoma`, `misskey`,
  `lemmy`, `iframely`, `vkshare`, `kakaotalk-scrap`, `googlemessages`,
  `pinterest/0.2`, `skypeuripreview`, or `microsoftpreview`. The request gets
  the stub.
- **Rule 2b.** The `User-Agent` contains one of `chatgpt-user`, `claude-user`,
  or `perplexity-user`. The request gets the usual response. These fetchers read
  the page for a person, for example an AI assistant that opens a link the
  person gave it.
- **Rule 3.** The `User-Agent` contains one of `bot`, `crawler`, `spider`,
  `preview`, `unfurl`, `embed`, `opengraph`, or `metatag`. If it starts with the
  exact bytes `Mozilla/`, it must also contain `compatible;` or `+http`, the
  marks a crawler adds to a browser-like string. The request gets the stub.
  This rule also selects search crawlers such as `Googlebot` and `bingbot`. The
  marks keep a browser whose device name holds such a word (a "CUBOT" phone)
  out of this rule.
- **Rule 4.** The root would otherwise answer an HTML page, including the
  generated index page, and one of these holds: the `User-Agent` is absent or
  does not start with the exact bytes `Mozilla/`; or the request has a
  `Sec-Fetch-Mode` or `Sec-Fetch-Dest` header that rule 1 does not accept (for
  example `Sec-Fetch-Mode: cors`, which a script sends when it fetches the
  address, whatever `User-Agent` it claims). The request gets the stub. This is
  a heuristic: most such clients read the page for its metadata. A text browser
  such as `w3m` is the exception, and the body of the stub is its way to the
  artifact.
- **Rule 5.** Otherwise the request gets the usual response.

Rules 2, 2b, and 3 match the `User-Agent` ASCII case-insensitively. Only the
first 1024 bytes of the `User-Agent` are inspected. A value that is not valid
UTF-8 is matched as bytes. No real platform crawler was used to test these
rules.

Rule 4 means that a plain HTTP client, such as `curl`, and a script that
fetches the address (a server-side `fetch`, or `fetch` in a web page) get the
stub for a publication whose root is an HTML page, the generated index page
included. When
the root serves a file that is not HTML (one media file, or one opaque file),
the same client gets the file itself, unless rule 2 or rule 3 selects its
`User-Agent` first. One consequence for people: a browser action that fetches
an HTML root without a navigation gets the stub. Firefox does this for "Save
Link As" and for "Save Page As" with "HTML only" (`Sec-Fetch-Mode: no-cors`,
`Sec-Fetch-Dest: empty`), so the saved file is the stub. The file path gives
the page itself. The file path under the root (for example
`/p/{canonical}/index.html`) always answers the file. This selection is a
convenience. It is not a security boundary. The stub discloses only what the
link preview is meant to show.

The answer is always `200`: conditional and range headers are ignored. Every
other request to the root gets the usual response plus `Vary: User-Agent,
Sec-Fetch-Dest, Sec-Fetch-Mode`. A request to another path gets the usual
response without that `Vary` value, because its answer does not depend on the
client.

The stub has the following lines, in this order. All text is HTML-escaped.
`{theme}` is the `background_color` of the card style, written as `#` and six
lowercase hexadecimal digits. `{image}` is the image rule below. `{site}` is
`site_name`. `{artifact}` is the URL of a file that a browser finds at the root:
the file that the root serves (for example `{base}/p/{canonical}/index.html`),
or each file of the generated index page. A line with a condition
appears only when that condition holds. "Description" means that the version
served now has a description.

| Line | Value | Condition |
| --- | --- | --- |
| `<!doctype html>` | fixed | always |
| `<html lang="en"><head><meta charset="utf-8">` | fixed | always |
| `<title>` | `title` of the version served now | always |
| `<meta name="description">` | `description` | description |
| `<link rel="canonical">` | `{base}/p/{canonical}/` | always |
| `<meta name="robots">` | `noindex, nofollow, noarchive` | always |
| `<meta name="theme-color">` | `{theme}` | always |
| `og:type` | `website` | always |
| `og:title` | `title` | always |
| `og:description` | `description` | description |
| `og:url` | `{base}/p/{canonical}/` | always |
| `og:site_name` | `site_name` | `site_name` configured |
| `og:image` | `{image}` | always |
| `og:image:width` | `1200` | generated card only |
| `og:image:height` | `630` | generated card only |
| `og:image:type` | `image/png` | generated card only |
| `og:image:alt` | `title` | always |
| `twitter:card` | `summary_large_image` | always |
| `twitter:site` | `twitter_site`, as `@` and the handle | `twitter_site` configured |
| `twitter:title` | `title` | always |
| `twitter:description` | `description` | description |
| `twitter:image` | `{image}` | always |
| `twitter:image:alt` | `title` | always |
| `</head><body>` | fixed | always |
| `<h1>` | `title` | always |
| `<p>` | `description` | description |
| `<p><a href="{artifact}">{artifact}</a></p>` | `{artifact}` | one line per file: the file the root serves, or every file of the generated index page, in inventory order |
| `</body></html>` | fixed | always |

The body shows the title, the description, and a link to each artifact file.
It exists for a person who receives the stub by mistake (a text browser, or a
browser that rule 3 takes for a crawler), so that the person sees what the link
is and where the artifact is. A link points to a file path, not to the root, so
it never leads back to the stub. One limit: an entrypoint in a subdirectory
(for example `pages/start.html`) is served at the root, so its relative links
resolve against the root there, and against `pages/` when it is opened through
its file path. Such links can then fail.

**Headers of the stub.** The base headers of section 11.2 (including
`X-Robots-Tag` and `Cache-Control: no-cache`; not
`Access-Control-Allow-Origin`), `Content-Security-Policy: sandbox
allow-downloads; default-src 'none'`, `Vary: User-Agent, Sec-Fetch-Dest,
Sec-Fetch-Mode`, and `Content-Type: text/html; charset=utf-8`. There is no
`ETag`. The page has no script and loads nothing; `allow-downloads` lets a
person follow a body link to a file that is served as an attachment.

**Image rule.** `og:image` is the custom image when the version served has a
`previewImage` whose committed media type is `image/png` or `image/jpeg`: the
ordinary file URL `{base}/p/{canonical}/{percent-encoded path}`. Otherwise it is
the generated card `{base}/og/{publicationId}.png`. The private API names the
same URL as `previewImageUrl` (section 5.13), computed by the same function.

**Card route.** `GET` or `HEAD /og/{publicationId}.png` returns a 1200x630
8-bit PNG of the version the publication serves now. The path is matched as
sent, before percent-decoding: exactly a strictly parsed `pub_…` identifier and
`.png`; a slug, another case, a suffix, or an encoded character is not a match.
Any other method on `/og/…` (including `POST`, `PUT`, `DELETE`, `PATCH`, and
`OPTIONS`) gets the same uniform plain-text `404` as an unknown path, with link
previews on or off, and no `Allow` header.
Headers: the base headers, `Content-Type: image/png`, `Content-Length`, an
`ETag` derived from the card style and text with SHA-256 (so `304` on a
matching `If-None-Match` needs no rendering), `Cross-Origin-Resource-Policy:
cross-origin`, and `Content-Security-Policy: sandbox; default-src 'none'`. The
card PNG is encoded twice with balanced compression, once without a row filter
and once with the adaptive filter, and the smaller file is sent, because the
pixels are the same either way.

**Failures.** A malformed or unknown identifier, a withdrawn or expired
publication, a tombstoned artifact, and an artifact past its scheduled deletion
are the uniform plain-text `404 Not found` of section 11.1, for the stub and for
`/og/…`. Nothing is answered before the identifier resolves. Without link
previews, `/og/…` is `404` and a crawler gets the normal page. A render that
fails (not observed; a unit test injects a panic) answers the plain-text
`503 Unavailable` of the public viewer, never a partial image. The server logs neither a publication
identifier nor a `User-Agent`.

**Cost bounds.** Rendering runs on the blocking pool, at most 2 renders at a
time. The render task owns its permit and inserts the finished card into the
cache itself, so a client that disconnects, or a timeout that drops the
request, neither lifts the bound nor loses the card. Finished cards are cached in memory by the SHA-256 of style and text,
bounded to 32 MiB in total with oldest-first eviction. Text beyond the first
1000 characters of a title or description does not enter layout. The cache is
lost on restart. A response hands out a shared handle to the cached bytes and
does not copy the PNG, so any number of simultaneous responses for one card
share one allocation; the 32 MiB bound counts each card once. A card that the
cache evicts stays in memory until the last response that holds it ends. The
listener itself does not cap connections or concurrent responses (section 7.1):
a reverse proxy must. These bounds were tested with unit tests of the cache and
the gate, not with a load test.

**What crawlers and platforms see.** A crawler that fetches the root receives
the capability URL (it is the URL that was pasted) and sees the title,
description, image, and `og:url`. Platforms cache cards by URL and may keep a
card after the link is withdrawn or has expired; this server cannot recall it
(see decision 15). The stub and the card are not indexed by search engines:
every response carries `X-Robots-Tag: noindex, nofollow, noarchive` and the stub
repeats it as a meta tag. A search crawler whose `User-Agent` contains `bot`,
`crawler`, or `spider` gets the stub, so it reads that tag too. Whether
a platform honors these headers for its own card cache is not exercised.

**Drawing.** The configuration (`docs/CONFIGURATION.md`) gives the colors, the
template or solid background, the text box, the two fonts, and the type scale;
the values in parentheses are the defaults. All text is drawn inside the text
box (`text_left`, `text_top`, `text_width`: 80 px from the left, top, and right
edges). Sizes are font sizes (the em square, as in CSS). A line pitch is the
font size times the line height in percent, divided by 100 and rounded half up
to whole pixels.

- The title uses `title_font` (DejaVu Sans Bold), with `title_tracking` pixels
  (0) added after each glyph. `title_sizes` (one size: 56 px on at most 3
  lines) is tried in order: the title is drawn at the first size at which all
  of it fits within the lines of that size and no glyph of it is wider than
  the text box, and a title that fits at none is cut at the last size. The
  pitch uses `title_line_height` (120).
- The description uses `description_font` (DejaVu Sans) at `description_size`
  (28 px) on at most `description_lines` lines (2), with the pitch from
  `description_line_height` (130), `description_gap` pixels (16) below the title
  block.
- `site_name` uses `description_font` at `site_name_size` (24 px), on one line
  at the left edge of the text box. The descent line of that line is 80 px
  above the bottom of the card, and nothing of it is drawn below that line.
  `draw_site_name = false` leaves it off the card (`og:site_name` is given
  either way).

The tallest text block is the tallest title block (lines times pitch, over all
sizes), the gap, and every description line; with the defaults it is 289 px.
Startup refuses a configuration in which `text_top` plus that height exceeds
630. That check does not consider the site name: a tall text block can overlap
a drawn site name. Lines
are fitted by glyph advances, and with negative tracking a full title line
keeps that many pixels for its last glyph. Drawing is clipped to the text box:
no pixel left of `text_left`, above `text_top`, or at or right of `text_left +
text_width` changes, so ink that reaches beyond its advance (a combining mark
at the start of a line, a stacked accent on the first line, a glyph wider than
its advance at the end of a full line) is cut at the edge. A glyph whose
outline is larger than the card is not drawn. The title and the description are
untrusted, and their cost is bounded as described under cost bounds. A
configured font file is operator input and is trusted like the configuration
file: startup checks that it parses and has usable metrics, which catches a
wrong file, and does not defend against a font crafted to cost much memory or
time when a glyph is outlined. Overflow ends in `…`; a word
longer than a line breaks inside the word. Control characters count as
whitespace and runs of whitespace collapse. The renderer uses only the two
configured faces, so glyph coverage is that of those fonts. The embedded DejaVu
Sans faces map Latin, Greek, Cyrillic, Arabic, and Hebrew letters; Japanese,
Korean, Hindi, Thai, and most emoji have no glyph in them. A character without a glyph
draws glyph 0 of its face: the missing-glyph box in the embedded faces, and
whatever a configured font holds there (possibly nothing). There is no text
shaping: glyphs are placed one by one from left to right, so right-to-left text
is not reordered, cursive letters are not joined, and combining marks are not
positioned. Nothing panics on any input;
the result is deterministic for one build and one configuration.

### 11.5 Data viewer profile

Applies only to a version committed with `presentationProfile:
"data-viewer-v1"` while the configuration enables that profile. Everything
else in section 11 applies unless stated here. When the configuration does not
enable the version's profile, every path of its publication (stable route,
the redirects to it, version route, preflight, and the link-preview card
`/og/{publicationId}.png`) answers the plain-text `503 Unavailable`; the
default policy is never substituted.

**Version routes.** The files of such a version are served under
`{base}/p/{canonical}/_v/{versionId}/{path}` (the `_` first segment is reserved
for server routes, so no bundle path can collide). A version route serves only
while its publication serves that version now: a pinned link its version, an
artifact link its newest version. Every request — `GET`, `HEAD`, range,
conditional, and `OPTIONS` — resolves the publication, compares the version
named in the URL (parsed as sent), and only then looks at the path and the
method. Any other version (foreign, uncommitted, historical, after an update,
expired, withdrawn, or deleted) is the uniform `404`, and a `304` is produced
only after this check. A non-canonical segment redirects (`308`) to the same
version route. Methods other than `GET`, `HEAD`, and `OPTIONS` are `404`.

**Stable routes.** `/p/{canonical}/` and `/p/{canonical}/{path}` answer
`307 Temporary Redirect` to the same path under the version route, with
`Cache-Control: no-store`, so each visit resolves the publication again. The
link preview stub (section 11.4) is decided first and is unchanged.

**Policy.** The policy of section 11.2 with three changes, and `<scope>` is the
version route:

```text
script-src <scope> 'unsafe-inline' 'wasm-unsafe-eval'
worker-src blob:
```

`'wasm-unsafe-eval'` permits WebAssembly compilation; JavaScript string
evaluation (`eval`, `new Function`, string timers) is blocked, and `blob:` and
`data:` scripts are not allowed. An opaque-origin page cannot start a worker
from an HTTP URL, so it starts a `blob:` worker that imports its script by
absolute URL inside the scope; the worker inherits this policy. No
cross-origin isolation headers are sent, so `SharedArrayBuffer` is unavailable.
CSP cannot bound worker count, CPU, or memory.

**Ranges and CORS.** As for the default profile (range reads, section 11.1),
responses add `Access-Control-Expose-Headers:
Accept-Ranges, Content-Range, Content-Length, ETag`, and `If-Range` is
evaluated. `OPTIONS` on a version
route answers `204` with `Access-Control-Allow-Methods: GET, HEAD`,
`Access-Control-Allow-Headers: range` (when requested), and
`Access-Control-Max-Age: 600`, only when `Access-Control-Request-Method` is
`GET` or `HEAD` and no request header other than `Range` is asked for; anything
else is the uniform `404`. Two range rules differ from section 5.8 here (the first holds on every public
route), because
a range reader in a browser needs them (Chromium's HTTP cache adds `If-Range`
to a range request when it holds part of the file, and DuckDB-WASM opens a file
with `HEAD` and `Range: bytes=0-`): `If-Range` with a strong entity tag
equal to the file's honors `Range`, and any other `If-Range` value (a weak
tag, a date, a different tag, or bytes that are not ASCII; only spaces and
tabs around the value are trimmed) makes the server
ignore `Range` and send the whole file (RFC 9110 section 13.1.5); and a
`HEAD`, which streams nothing, may describe a range larger than
`maxRangeBytes` (the reader opens files with `HEAD` and `Range: bytes=0-`).
Every `GET` range keeps the bound. More than one `If-Range` header is `400`
here as well, since no browser sends two. On the private download route
`If-Range` stays `400`, and outside the version route and site origins the
bound applies to `HEAD` too. A custom `previewImage` of a data-viewer
version is named by its stable path (section 11.4), which answers `307` to the
version route; link-preview fetchers follow it.

### 11.6 View counts

Optional, off by default; `[public.view_counts]` in `docs/CONFIGURATION.md`
turns it on. Nothing in a response changes: the viewer only observes requests.

A request is counted when all of these hold: it is a `GET` of a link's root,
`/p/{canonical}/`; it has no `Range` header; it is not a prefetch or prerender
(`Sec-Purpose`, `Purpose`, or `X-Moz` naming one); and the root answered `200`,
`304`, or the `307` of a data-viewer version (section 11.5). The redirect to the
canonical segment, files under the root, version routes, `HEAD`, and failures
are never counted.

A counted request is then sorted by its headers:

| Request | Counted as |
| --- | --- |
| A known link preview fetcher (the `User-Agent` fragments of section 11.4) that does not navigate | preview |
| A browser-like `User-Agent` (`Mozilla/…`) that navigates or sends no fetch metadata, without an automation or crawler mark | view |
| Anything else: no `User-Agent`, a plain HTTP client, a headless or scripted browser, a crawler, a reader such as `ChatGPT-User`, a script or element fetch | not counted |

A view also counts a visitor the first time its salted key (link, address,
`User-Agent`) is seen that UTC day; section 5.4b describes the estimate. The
address is the TCP peer's, or, when the peer is a loopback address and
`client_ip_header` is configured, the single IP address in that header.

Counting never delays or fails a response: events go to a bounded queue and
are dropped when it is full, and a background task writes them in batches.
Neither a publication identifier nor a visitor key is logged. Rows are kept
after a withdrawal and deleted with the artifact's tombstone.

### 11.7 Direct profile

Applies only to a version committed with `presentationProfile: "direct-v1"`
while the configuration enables that profile, which requires
`[public] site_base_url`. `docs/DIRECT_SITES.md` is the full description; this
section fixes the wire behaviour.

**Site origin.** The publication `pub_<32 hex>` has the origin
`{scheme}://<32 hex>.{site host}[:port]` of the site base. Only that exact
host names it.

**Host dispatch.** Before any route is matched, a request whose `Host` names a
host inside the site domain (compared without case, without one trailing dot,
with any port) is answered by the site routes only. Any other request,
including one without `Host`, is answered by the routes of section 11.1 only.
A request with more than one `Host` header is the uniform `404`.

**Site routes** (`GET` and `HEAD`):

| Route | Result |
| --- | --- |
| `/` | As `/p/{canonical}/` in section 11.1. |
| `/{path}` | As `/p/{canonical}/{path}`. `If-Range` is evaluated, and a `HEAD` may describe a range larger than `maxRangeBytes`, as in section 11.5. |

A host that names no publication, an unknown or withdrawn publication, a
version of any other profile, an unknown path, and any other method are the
uniform `404`. A disabled profile is the plain `503` on both origins. There is
no canonical redirect, link preview stub, version route, or preflight.

**Share origin.** A stable path of a direct version that names a committed
file answers `307` with `Cache-Control: no-store` and a `Location` on the site
origin with the same path and query; an unknown path is the uniform `404`. A
non-canonical segment is redirected to the canonical one first (`308`). The
link preview stub (section 11.4) answers at the root before the redirect, and
its file links point to the site origin.

**Headers.** A site response carries the policy below instead of the one in
section 11.2, where `{own}` is the site origin; an SVG file keeps the policy
of section 11.3.

```text
default-src 'none'; script-src {own} 'unsafe-inline' 'unsafe-eval' blob: data:; style-src {own} 'unsafe-inline' blob: data:; img-src {own} blob: data:; media-src {own} blob: data:; font-src {own} data:; connect-src {own} blob: data:; worker-src {own} blob:; manifest-src {own}; frame-src 'none'; object-src 'none'; form-action {own}; base-uri 'none'; frame-ancestors 'none'
```

It also carries `Cross-Origin-Resource-Policy: same-origin`,
`Cross-Origin-Opener-Policy: same-origin`, and
`Cross-Origin-Embedder-Policy: require-corp`, and no
`Access-Control-Allow-Origin`. The other headers of section 11.2 are
unchanged.

**View counts.** A `GET` of a site's root is counted under the rules of
section 11.6. The `307` from the share origin to a site is not counted.
