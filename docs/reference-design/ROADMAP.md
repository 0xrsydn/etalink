# Etalink roadmap and release gates

Status (2026-10-08): the local Rust prototype is implemented and a reduced
public release is in use. The reduced release serves public read-only links
(Publications) inside a sandboxing content security policy. It skips share
grants and the separate content domain of the original design; section 4
records that deviation.

A ticked box names the test that covers it. A test is evidence of behavior, not
a security certification. Unticked boxes are not implemented or not verified.
Deployment facts (hosts, hostnames, buckets, backups) belong to the operator's
infrastructure repository and are not recorded here.

## 1. Settled decisions

| Decision | Outcome |
| --- | --- |
| Artifact form | Finished static bundles and files; no server-side programs |
| Language | Rust for the service, CLI, and shared policy library |
| Repository | Separate application repository, consumed by the operator as a flake input |
| Metadata and storage | One local SQLite authority; objects on local disk or an S3-compatible bucket |
| Upload versus disclosure | Uploading never discloses; a Publication is a separate, scoped action |
| Private access | Authenticated API on loopback or a Tailscale address; CLI download for the owner |
| Public access | Read-only links on one sandboxed origin; a link follows the newest version unless pinned |
| Browser capabilities | Scripts, assets, and WebAssembly modules from the publication's own path; no storage, workers, forms, popups, or external hosts |
| Agent authority | Scoped credentials; `publish_public` is required to create a link |
| Process isolation | One process with two listeners (private API, public viewer) |
| Retention | Bounded abandoned-upload retention, tombstones, scheduled deletion, and an offline `cleanup` command |
| Interface order | CLI and API first; MCP later, over the same API |

## 2. Open decisions

| Decision | Current position | Required resolution |
| --- | --- | --- |
| Release process | Every crate is `0.1.0`; no tags or changelog | Define version bumps, build identity, and schema-version rules |
| Share Grants | Not implemented; the share routes answer `unsupported` | Review the protocol, cookie policy, and replay behavior before building |
| Content domain | One sandboxed origin on the operator's domain | Decide whether confidential use needs a separate registered domain with an origin per version |
| Private owner viewing | CLI download only | Decide whether an owner browser login is needed |
| Connection count | Each connection is time-limited; the number of open connections is not capped | Decide whether the server or the reverse proxy caps connections |
| Supply-chain checks | `cargo audit` is run by hand; no license check | Decide whether advisories and licenses gate the Nix checks |
| Independent review | Automated review only | Arrange a review before confidential use or broader access |

Do not enable a security-sensitive feature with a permissive fallback because
one of these decisions is unresolved. Unsupported features fail explicitly.

## 3. Local prototype gate

Implemented: the policy library, manifest validator, private upload API, CLI,
and public viewer. Tests use disposable storage and synthetic artifacts. See
[`../TEST_STRATEGY.md`](../TEST_STRATEGY.md) for the layers and the full list.

- [x] Missing, expired, and insufficient credentials fail for every operation.
  Server `every_private_route_requires_a_credential` and
  `every_private_route_requires_its_scope`; e2e
  `a_bad_credential_is_refused_by_every_command_and_changes_nothing`.
- [x] An upload-only credential cannot share, publish publicly, or mint
  credentials. `an_upload_only_credential_cannot_read_delete_or_list` and
  `publishing_requires_the_scope_and_the_owning_namespace`. The share routes
  answer `unsupported`. No API route mints a credential; `provision` is a
  local command.
- [x] Namespace and version access cannot be bypassed by changing identifiers.
  `a_foreign_namespace_identifier_is_not_found_on_every_route` and
  `another_namespace_and_unknown_versions_are_not_found`.
- [x] Traversal, encoded separators, duplicate paths, and reserved routes fail.
  Core `tests/bundle_validation.rs`, including
  `encoded_and_escaped_forms_are_refused`,
  `duplicate_declared_names_are_refused`, and
  `reserved_namespace_paths_are_refused`.
- [x] Symlinks, path-swap races, special files, and implicit
  working-directory uploads are rejected.
  `symlink_fifo_and_device_inputs_are_refused_before_any_request`,
  `a_file_swapped_after_selection_is_refused_and_never_finalized`, and the
  e2e `local_inputs` suite.
- [x] File-count, byte, request-body, concurrency, and timeout limits hold
  while streaming. `file_count_is_bounded`,
  `an_oversized_request_body_is_refused_without_echoing_it`,
  `concurrent_admissions_cannot_exceed_the_quota`, and the e2e `slow_clients`
  suite for the time limits of [`../API_CONTRACT.md`](../API_CONTRACT.md)
  section 7.1.
- [x] Hash and size mismatches, partial uploads, and interrupted finalization
  remain private. `a_server_digest_mismatch_fails_the_publish_and_never_finalizes`,
  `a_failing_body_stream_removes_the_partial_object`, and
  `concurrent_record_and_finalize_never_commits_a_partial_inventory`.
- [x] Finalization and idempotent retries do not create duplicate or partial
  versions. `concurrent_finalize_commits_exactly_one_version` and
  `concurrent_reservation_with_one_key_creates_one_reservation`.
- [x] Delete and finalize races cannot expose tombstoned versions.
  `concurrent_finalize_and_delete_never_exposes_a_tombstoned_version` and
  `a_tombstone_withdraws_publications_and_denies_public_reads`. Share races
  do not apply until Share Grants exist.
- [x] Logs and errors contain no credential, capability, or artifact-body
  material.
  `the_server_log_never_contains_a_secret_or_a_publication_identifier` and
  `a_credential_echoed_by_the_server_is_redacted`.
- [ ] Parser and path-validator fuzzing covers malformed input and resource
  exhaustion. Not done: the validators have table-driven tests only.
- [x] Formatting, linting, unit tests, dependency advisories, and license
  checks pass. The Nix checks run formatting, Clippy, every test suite,
  `audit` (RustSec advisories), and `deny` (licenses, wildcard requirements,
  crate sources). The advisory database is pinned, so `audit` is only as
  current as the pin; see [`../DEVELOPMENT.md`](../DEVELOPMENT.md).

Gate: local correctness tests pass. This is not public-use qualification.

## 4. Browser isolation

The original design asked for a trusted broker, an origin per Artifact Version
on a separate registered domain, and an activation protocol. The reduced
release replaces these with one mechanism: every public response carries a
server-set `Content-Security-Policy` with `sandbox` and without
`allow-same-origin`, so a page runs in an opaque origin, and fetch directives
confine loads to the publication's own path. See
[`../API_CONTRACT.md`](../API_CONTRACT.md) section 11.

Covered for public links:

| Scenario | Result | Evidence |
| --- | --- | --- |
| A page requests another publication's files | Blocked by the fetch directives | Policy assertions: server `tests/publications.rs`; e2e `public_links` |
| A page requests the private API or an external host | Blocked | Headless Chromium 147, recorded in the contract |
| A page reads cookies or browser storage | Throws in the opaque origin | Headless Chromium 147, recorded in the contract |
| A page opens a form, popup, or worker | Denied by the policy | Policy assertions only; not exercised in a browser |
| Missing or withdrawn link on any file, `HEAD`, range, or conditional request | Uniform `404`, no metadata | e2e `public_links` and `expiry` |
| Link withdrawn or artifact deleted | Next request denied | e2e `public_links` |
| Arbitrary title or filename in the listing | Escaped; no markup | `index_text_is_escaped_and_links_are_encoded` |

Not covered:

- Firefox and WebKit. Only Chromium was exercised, and by hand: the repository
  has no automated browser test.
- Mobile video seeking and browser history behavior.
- Every Share Grant scenario of the original matrix: activation ticket replay,
  grant revocation after cookie issuance, per-version cookie and storage
  separation, and unauthenticated preview requests. These return when Share
  Grants are designed.

Gate for confidential use: Share Grants or an equivalent restriction, the
content-domain decision in section 2, and an independent review of the policy
and authentication behavior.

## 5. Deployment qualification

The operator owns deployment. This repository supplies the checks an operator
can run; it holds no record of a deployed system.

- [x] S3 adapter compatibility, including multipart cleanup and range reads.
  `crates/etalink-store/tests/s3_live.rs`, run against Garage and R2; see
  [`../DEVELOPMENT.md`](../DEVELOPMENT.md).
- [x] The public listener cannot reach private or publisher routes.
  `the_private_api_is_not_reachable_through_the_public_router` and
  `the_two_listeners_serve_disjoint_routes`.
- [x] Wildcard, LAN, and public binds and insecure public base URLs are
  refused before binding. The e2e `startup` suite.
- [x] Restarts retain metadata, and withdrawn links stay withdrawn.
  `public_links_and_private_state_survive_a_server_restart`.
- [x] Artifact deletion blocks new reads before object deletion completes.
  The e2e `retention` suite and db `tests/tombstones.rs`.
- [ ] Anonymous bucket reads, website access, and alternate public aliases
  fail on the deployed bucket.
- [ ] Unknown hosts and forged forwarded-address headers cannot bypass policy
  at the reverse proxy.
- [ ] Load tests stay inside agreed budgets.
- [ ] Slow clients and disconnects release buffers, connections, and upload
  reservations. The e2e `slow_clients` suite shows that stalled clients lose
  their connection and that a stalled upload records nothing. Not shown: a
  client that reads very slowly without stalling, many connections at once,
  and the reservation of a stalled upload, which stays until it expires.
- [ ] Database and storage outages deny reads and do not expose partial
  uploads.
- [ ] Backup and restore testing proves that withdrawn access is not
  resurrected.
- [ ] Credential rotation, incident disable, and deployment rollback are
  tested.

Gate: the operator approves each widening of public use. A passing build or a
successful upload alone is not approval.

## 6. Limited personal release

Current position: reviewed, non-sensitive outputs and a small set of publisher
credentials. Anyone with a link can read it, and downloaded copies cannot be
recalled. There is no open gallery and no anonymous upload.

Before confidential use or broader access:

- Complete the independent security review, then resolve findings or record
  explicit acceptance of bounded residual risks.
- Monitor errors, transfer volume, storage growth, and credential misuse
  without collecting artifact content or bearer secrets.
- Keep a rollback that disables public delivery and publishing while
  preserving state. It must not purge stored objects automatically.

## 7. Later work

### Share Grants

Design and build version-pinned grants, per-viewer revocation, and browser
sessions. Resolve the content-domain decision first, and restore the Share
Grant rows of the browser matrix in section 4 as required tests.

### MCP

The local stdio adapter, `etalink mcp`, is built ([`docs/MCP.md`](../MCP.md)):
a thin adapter over the same client code, with upload-path confinement,
credential scope, redaction, and tool-call permission boundaries tested. Still
to do: protocol revision 2026-07-28 (`server/discover` and per-request
`_meta`), and a remote MCP endpoint on the server, which needs its own
authorization design (OAuth) and threat-model review. Neither gives agents
deployment or storage-administration authority.

### Richer presentation

Open Graph link previews for public links are implemented (API contract
section 11.4): an optional preview page for link preview fetchers and other
automated clients, an optional
description and PNG or JPEG preview image in the manifest, and a card drawn from
text only. WebAssembly modules are served to the page (worker threads remain
blocked). The opt-in `data-viewer-v1` Presentation Profile (API contract
section 11.5, `docs/DATA_VIEWER.md`) adds Parquet files, `blob:` workers, and
WebAssembly compilation without JavaScript `eval` for a `web` bundle that
queries its own data in the browser, served from version routes. Still
deferred: threaded WebAssembly (SharedArrayBuffer), optional embedding,
PDF preview, thumbnails generated from content, link previews for restricted
links, and additional browser profiles; evaluate each separately. Rendering
or transcoding on the server requires a new sandbox and threat-model review; it
is not a small viewer feature.

### Edge delivery

Storage on R2 is supported. Serving from an edge is not. Before adding it,
define edge authorization, revocation latency, cache behavior, deletion, outage
handling, and cost limits. Do not expose restricted content through a public
bucket or a stale edge cache to improve availability.
