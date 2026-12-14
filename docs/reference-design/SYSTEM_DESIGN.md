# Etalink system design

Status: proposed. Read the [security design](SECURITY.md) before implementation.
All commands, routes, and schemas below are proposed interfaces, not existing tools.

## 1. Scope

One Owner publishes through approved clients. Viewers can be external users
without Tailscale. Public registration and anonymous uploads are out of scope.

Support these finished outputs:

| Kind | Input | Presentation |
| --- | --- | --- |
| `web` | HTML, CSS, JavaScript, and local assets | Isolated browser page |
| `media` | Browser-supported video, audio, or raster image | Trusted minimal viewer on the version origin |
| `file` | Other files, including PDF and archives initially | Download with attachment disposition |

A React application must arrive as a built static bundle. A video must arrive
already rendered. A browser game must work without a server-side runtime.
Unsupported codecs or browser capabilities produce a clear error or download,
not an automatic conversion job or a weaker security profile.

Non-goals for the first release:

- Running build scripts, package installers, containers, or uploaded programs.
- Live AI proxies, backend applications, databases for games, or multiplayer servers.
- Server-side screenshots, transcoding, or remote URL imports.
- Public galleries, comments, analytics scripts, and a full administration UI.
- ZIP extraction, uploaded plugins, and automatic Cloudflare replication.

## 2. Rust implementation

Use one Rust workspace with small components:

| Component | Responsibility |
| --- | --- |
| Core library | Domain types, policy, path validation, and lifecycle rules |
| Server binary | Private publishing API, public share broker, and content gateway |
| CLI binary | Validate, upload, inspect, share, revoke, and download |
| Future MCP adapter | Translate tool calls into the same client API |

Candidate libraries are Tokio, Axum/Tower, Serde, Clap, SQLx with SQLite,
`aws-sdk-s3`, rustls, and tracing. Select maintained releases and pin the lockfile
when implementation starts. The Rust minimum version and Nix packaging need
verification against the selected dependency versions.

Use maintained cryptographic libraries and operating-system randomness. Do not
implement cryptographic primitives or a custom token signature format. Prefer
opaque random credentials with server-side revocation over self-contained tokens.

Avoid application `unsafe` code. Review dependency advisories, licenses, native
code, and build scripts. Rust does not remove authorization or browser risks.

The trusted viewer uses escaped server-rendered HTML and small, fixed browser
scripts. A JavaScript application framework is not required. Uploaded JavaScript
is content, not a trusted part of the service.

## 3. Runtime boundaries

```text
Approved agents / CLI / future MCP
                 |
        Tailscale + scoped credential
                 |
        Private publishing listener
                 |
           Rust service
         /              \
 SQLite policy/state   Private Garage bucket
         \              /
          Read authorization
                 |
        Public read-only listener
                 |
          Caddy HTTPS ingress
           /             \
 trusted share broker    isolated version origins
 share.example.com        <version-id>.usercontent.example.net
```

`usercontent.example.net` is a reserved example, not a selected domain.
Production active content requires a separately registered domain under operator
control. DNS and wildcard TLS must be qualified before public deployment.

The initial service is one process with separate private and public listeners.
The public router exposes no publishing, administration, or bucket-management
routes. Caddy must not proxy the private listener. Reject unexpected Host and
Origin values; trust forwarded headers only from the configured proxy.

This is an application boundary, not process isolation. A server-process exploit
can reach its SQLite state and dedicated storage credentials. Limit those
credentials to this service. Evaluate splitting the gateway into a read-only
process before broad or confidential use; record the remaining risk explicitly.

Run a single instance initially. Do not share SQLite through S3 or network
filesystems. Multi-replica authorization and replication are separate designs.

## 4. Artifact representation

Example client bundle:

```text
physics-demo/
├── artifact.json
├── index.html
└── assets/
    └── app.js
```

```json
{
  "schemaVersion": 1,
  "title": "Physics demo",
  "kind": "web",
  "entrypoint": "index.html"
}
```

The CLI can generate this manifest for a single HTML or media file. The server
validates it independently. Schema errors and unknown policy-affecting fields
fail closed. Reject unsupported kinds and presentation capabilities.

The manifest cannot assign access permissions, storage endpoints, response
headers, external credentials, or executable server handlers. A future requested
Presentation Profile remains subject to server policy.

A server-generated inventory records each file's normalized path, byte length,
SHA-256 digest, and approved media type. The entrypoint must name an included
file. Do not trust client-supplied hashes or media types without validation.

Store blobs under server-generated immutable version keys. Do not map a URL path
directly to an arbitrary S3 key. Resolve it through the committed inventory.

## 5. Metadata and authority

SQLite holds:

- Artifacts: owner namespace, identifier, title, and tombstone state.
- Versions: immutable identifier, schema, profile, inventory, and storage placement.
- Uploads: publisher identity, reserved quota, state, and expiration.
- Share Grants: version, credential hash, expiration, and revocation state.
- Publications: explicitly public versions and withdrawal state.
- Publisher credentials: hashes, allowed actions, namespace, quotas, and expiry.
- Browser viewing sessions and short-lived activation tickets.
- Audit events without secrets or uploaded content.

Storage credentials stay in the operator's secret store and runtime credentials,
not SQLite or artifact manifests. The bucket contains content, not application
authentication secrets. Metadata and share state still require encrypted backups.

Access model:

| Mode | Meaning |
| --- | --- |
| Private | Owner-authorized API access only; no share grant and no public publication |
| Link | A particular version has an active bearer Share Grant |
| Public | A particular version has an active Publication |

A version can have several independent grants. Revoking one does not revoke the
others. The presence of a grant does not make the version public.

Owner-only browser login is deferred. The initial owner can download private
content through the authenticated CLI. Browser viewing requires an explicit
Share Grant or Publication. Do not send a publisher credential to a browser page.

Grants bind to an immutable version. Uploading a new version does not move any
grant or expose the new content. Mutable public aliases are future work and
must not silently change restricted grants.

## 6. Publication lifecycle

1. The client selects an explicit file or output directory.
2. The CLI validates paths and displays the inventory and requested operation.
3. The server authenticates the Publisher and reserves bounded upload capacity.
4. The client streams files into a server-created upload session.
5. The server enforces limits, normalizes paths, and computes file digests.
6. Finalization verifies that every declared file is durably stored.
7. A SQLite transaction commits the immutable version and upload result.
8. A separate authorized operation creates a Share Grant or Publication.

Uploads are private until step 8. A lost share response must not cause a retry to
publish publicly. Idempotency keys belong to one credential and one request
fingerprint; reuse with different input fails. Share-secret retry handling must
be specified without retaining plaintext grant secrets indefinitely.

There is no transaction across SQLite and S3. Incomplete object writes remain
unreferenced and unreadable. An interrupted metadata commit cannot expose a
partial version. Scheduled cleanup removes abandoned uploads only after their
expiry and after confirming that no committed version references them.

Stream bounded buffers; do not load a video or complete bundle into RAM. Reserve
quota for concurrent uploads. Do not use client Content-Length as the sole limit.
Initial ceilings for bytes, file count, paths, concurrency, and duration are
mandatory configuration, with conservative defaults determined in staging.

## 7. CLI and API

Proposed usage:

```bash
etalink publish ./dist --title "Physics demo"
artifact share art_123 --version ver_456 --expires-in 7d
etalink publish ./demo.mp4 --visibility link --expires-in 7d
artifact revoke share_789
etalink download art_123 --version ver_456 --output ./download
```

`publish` without a visibility flag uploads privately. A CLI convenience flag
can request a second sharing operation, but the API enforces distinct upload,
share, and public-publication permissions. A prompt is not a security boundary.
An upload-only agent credential cannot mint a link by bypassing the CLI.

Proposed private routes:

| Operation | Route |
| --- | --- |
| Create bounded upload | `POST /v1/uploads` |
| Stream one declared file | `PUT /v1/uploads/{id}/files/{file-id}` |
| Finalize immutable version | `POST /v1/uploads/{id}/finalize` |
| Create version-pinned grant | `POST /v1/versions/{id}/shares` |
| Revoke grant | `DELETE /v1/shares/{id}` |
| Make version public | `POST /v1/versions/{id}/publication` |
| Withdraw public access | `DELETE /v1/versions/{id}/publication` |
| Remove artifact access | `DELETE /v1/artifacts/{id}` |

The finalized API must include bounded listing, authenticated downloads, and
machine-readable errors. No API route accepts an arbitrary storage URL or shell
command. The [security design](SECURITY.md) defines the public viewing flow.

JSON output includes artifact ID, version ID, access state, and a share URL only
when one was requested. Share URLs are secrets in link mode. Do not include them
in routine diagnostics, traces, or metrics.

The future MCP adapter must enforce the same permissions and local file policy.
It must not turn an arbitrary model-supplied path into permission to upload that
path. Agents running as the same Unix user are not isolated from each other's
credentials merely because they use different API keys.

## 8. Storage and media delivery

Wrap the required storage operations: put, get, head, delete, bounded multipart
upload/abort, and byte-range reads. Use the S3 SDK without assuming complete AWS
feature parity. Configure the Garage endpoint and addressing style explicitly.

The gateway authorizes every request before reading storage. This includes HEAD,
conditional requests, byte ranges, entrypoints, and nested assets. Authorization
failures must not expose file length, metadata, or existence.

Support bounded single-range requests for video seeking. Reject abusive or
unsupported multiple ranges. Test 206/416 responses, conditional requests,
client disconnects, backpressure, and authorization after revocation. A complete
video must not be buffered to answer a small range request.

Restricted content uses `Cache-Control: private, no-store` and bypasses shared
caches. Start public content with revalidation rather than long-lived caching.
Public-content caching is a later policy with a documented withdrawal delay.

Do not return permanent storage URLs. Do not use presigned S3 URLs as share URLs:
they bypass per-request application revocation until they expire.

## 9. Configuration and deployment

Configuration controls listeners, approved hosts, content-domain suffix, storage
endpoint, bucket, profile allowlist, grant lifetime ceilings, quotas, and logs.
Artifact manifests cannot override these values. Invalid security configuration
must prevent startup rather than activate permissive defaults.

Run under a dedicated unprivileged account with systemd hardening, resource
limits, restricted writable paths, and no deployment keys. Provision service
secrets through an external secret manager (such as systemd credentials,
sops-nix, or agenix). Build before deployment.

Back up SQLite using its supported online backup procedure and back up referenced
objects. Test restoration while ingress is disabled. Revoke restored grants,
sessions, and publisher credentials before reopening to avoid resurrecting
previously revoked access. Rotate affected runtime credentials after compromise.

## 10. Future Cloudflare integration

Keep logical version IDs and share URLs independent of object locations. Add R2
as a tested storage adapter, not as a replacement authorization system.

Start with explicit copies of selected public versions. Verify length and digest
before recording another location. Do not fail over to an unchecked or obsolete
copy. Cloud copies expand the set of operators able to access plaintext.

Restricted edge serving is separate work. A Worker must obtain current access
policy or implement an explicitly bounded revocation protocol. Backend failure
must deny access; it must not enable public-bucket fallback.

Cloud integration must define:

- Who is authoritative for grants, version state, and withdrawals.
- Which content may leave the private infrastructure.
- Revocation behavior during partitions and outages.
- Cache purge, object deletion, retries, and backup retention.
- Transfer and request budgets, abuse controls, and audit coverage.
- Certificate coverage for per-version hosts; do not assume a zone certificate
  covers an extra subdomain level.

No multi-master metadata, background mirroring, or transparent failover is
required for the first release.
