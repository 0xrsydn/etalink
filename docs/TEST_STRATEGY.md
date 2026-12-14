# Test strategy

Scope: what each test layer is for, where it runs, and why the remaining unit
tests exist. Passing tests are not evidence that the application is secure.

## 1. Layers

| Layer | Where | What it drives | Count |
| --- | --- | --- | --- |
| End to end | `crates/etalink-e2e/tests/` | The real `etalink-server` and `etalink` binaries, over loopback TCP, with a temporary data directory | 81 |
| Property & model | `crates/etalink-props/tests/` | Hegel (`hegeltest`) property-based parser suites and sequential/concurrent stateful models over real SQLite + filesystem storage | 12 |
| Integration | `crates/*/tests/` | A crate's public API: the axum router in process (`etalink-server`), SQLite and the filesystem store (`etalink-db`, `etalink-store`), the CLI binary against a stub HTTP server (`etalink-cli`) | 499 |
| Unit | `src/**` (`#[cfg(test)]`) | Pure parsers and validators, and checks that need private state | 233 |

Counts from `cargo test --workspace` on 2026-10-18 (813 tests; upstream
`d27e00a6` had 70, 418, and 202). The browser and compatibility suites of
section 5 are not counted here.

Prefer the outermost layer that can see the behavior. A unit test earns its place
only when it is a table-driven test of a pure, security-relevant parser or
validator (bundle paths, identifiers, slugs, media types, durations, limits,
request decoding) where boundary tests would be combinatorially expensive, or
when it checks a time-of-check race or a fail-closed decoder that no public API
can reach. Everything else is asserted at a public boundary, and the unit test is
deleted.

### End to end

The harness (`crates/etalink-e2e/src/lib.rs`) provisions credentials with the real
`etalink-server provision`, starts the server with filesystem storage and two
loopback ports (private API, `--public-bind`/`--public-base-url`), runs the real
CLI, and fetches public URLs from the public listener with a raw HTTP/1.1 client.
Each test owns its stack, so tests run in parallel. Every server invocation the
harness makes (serve, `provision`, and the one-shot startup runs) gets
`--config <temp dir>/server.toml`, which selects filesystem storage below the
temporary directory, runs with a cleared environment, and has an invalid decoy
configuration planted at the `HOME` location. The server stops looking at the
first step, so neither a user file nor `/etc/etalink/config.toml` on the
host can supply real storage or credential sources; a run that fell through to
the decoy would fail to start. A stack started with `Options::link_preview` rewrites that file with the
`[public]` and `[public.link_preview]` tables, using the stack's ports. The
suites:

| Suite | Asserts |
| --- | --- |
| `private_flow` | publish, list, inspect, download, delete; bad credential on every command; another namespace sees nothing; scopes; no public listener; a symlinked download root and a symlinked destination file are refused; results carry no local path |
| `public_links` | public URL, CSP `sandbox` with no `allow-same-origin`, `allow-forms`, `allow-popups`, `allow-top-navigation`, or wildcard source, `nosniff`, CORS, served types, a WebAssembly module served as `application/wasm`, HEAD, ranges, `If-None-Match`, canonical slugs, 308 redirects, malformed segments, retitled update keeping its URL, `make-private`, pinned links, delete, listener separation, restart, log hygiene |
| `expiry` | `--expires-in 2s`, then a uniform 404 for every request shape; expiry kept by updates and replaced by `make-public` (every `expiresAt` bounded by clock readings before and after the command); unusable durations |
| `retention` | `--temporary 2s`: share, then the artifact is gone for every reader before any cleanup; offline `cleanup` records the tombstone and removes every object, a second pass finds nothing; `retain --delete-after` / `--keep` replace and cancel; the `delete` scope and the namespace are required; a credential without `delete` cannot create a temporary link (nothing becomes public), and its `--update --temporary` or `--update --delete-after` uploads nothing, so an existing link keeps serving the original; `--delete-after` on a private artifact, the link-outlives-deletion note, an update reporting the schedule, and `--temporary` conflicts |
| `link_previews` | with `[public.link_preview]` written into the harness configuration (`Options::link_preview`): a crawler `User-Agent` gets the Open Graph stub (every tag, `X-Robots-Tag`, `Vary: User-Agent, Sec-Fetch-Dest, Sec-Fetch-Mode`, `og:image` equal to the CLI's `previewImageUrl`) while a browser gets the uploaded bytes; the generated card is a 1200x630 PNG with `ETag` and `304`; `--preview-image` names the file URL and serves the uploaded bytes; bad images and descriptions stop before any upload; a supplied manifest refuses the flags; an update shows the new title at the same URL; `make-private` and a two-second expiry make the stub and the card the uniform 404; hostile text is escaped and still draws a card; each listed preview `User-Agent` token gets the stub, each listed reader token gets the file, `Googlebot` and `bingbot` get it through the generic words, a browser navigation (`Sec-Fetch-Mode: navigate` or `Sec-Fetch-Dest: document`) gets the file, a script that claims a browser `User-Agent` and sends `Sec-Fetch-Mode: cors` gets the stub on an HTML root, and `curl` gets the stub on an HTML root and the file on a media or file root; a valid template starts the server and a 100x100 PNG, a non-PNG file, a missing file, an unknown key, bad colors, an empty `site_name`, a text box or type scale outside its bounds, and a missing or invalid font file stop it at startup; `POST`, `PUT`, `DELETE`, `PATCH`, and `OPTIONS` on `/og/…` get the uniform 404 with the feature on and off; without the table there is no `Vary`, no `previewImageUrl`, and `/og/…` is 404. PNG fixtures are generated in the test; no binary file is committed |
| `local_inputs` | unsafe and ambiguous local inputs refused before any upload; warnings; generated and supplied manifests; a refused 4 MiB file reports the server's `unsupported` refusal (exit 3), which the server sends before the rest of the body arrives, and a 20 MiB one never reports the CLI's own unfinished body as the cause (both fail against the CLI before 2026-11-20 with "the request ended before the file was fully sent"); the wording of both outcomes, independent of which arrives first under load, is pinned by the `etalink-cli` unit tests `a_closed_connection_names_the_likely_refusal_even_with_a_long_transport_error` (the hint survives the 200-character message bound) and `a_server_answer_is_reported_unchanged_when_the_body_was_cut_off` |
| `startup` | wildcard, LAN, and public binds, insecure public base URLs, and unusable limits refused before binding, each asserted by its specific configuration-rejection message (an operating-system bind failure does not satisfy it), each with a control that runs; a partial `[limits]` table runs, and a zero, over-ceiling, unknown, or wrongly typed value, or one that breaks a relation with a default (`max_file_bytes` lowered below the default `max_range_bytes`), is refused with a message that names the table key and never the contract name (`startup::unusable_limits_tables_are_refused_by_their_key`) |
| `isolation` | the server loads the harness configuration, reports its path, ignores the decoy user file, and stores objects below the temporary directory |
| `wire_contract` | raw HTTP: health, error envelopes, the upload protocol, wire field names, download headers, tombstones |
| `slow_clients` | with both time limits at two seconds, over raw TCP: a silent connection on each listener, a stalled and a dripped request head, an idle connection after a response, a JSON body that never arrives, a stalled upload (nothing recorded), and a reader that stops reading while a steady reader receives the whole file |
| `dropped_connections` | requests that disconnect at every stage of an upload, and a publisher killed (`SIGKILL`) at varied moments: the server still accepts writes, every listed artifact downloads whole, and the server logs no error of its own |
| `interrupted_publish` | with one concurrent upload allowed: a publisher stopped by `SIGTERM` or `SIGINT` at varied moments leaves the slot free for the next reservation at once, lists only committed artifacts, and an abort request whose client disconnects leaves the server working |
| `data_viewer` | with `Options::presentation_profiles`: the capability report for an upload-only credential names no secret, namespace, or data path; `401` without a credential; `/healthz` unchanged; with the profile disabled the CLI (exit 3) and the raw API (`501`) refuse a profile manifest and nothing is listed; unknown and repeated configured profiles stop startup; the stable root's `307` to the version route, the data-viewer policy, script type correction, suffix and middle ranges, `HEAD`, `304`, an accepted and a refused preflight; the update race (version A's remaining chunk is the uniform `404`, never B's bytes; reload moves to B); a bad trailer (exit 4) and `PARE` (exit 3) leave nothing listed and `check` reports them; restart with the profile disabled answers `503` and recovers; a foreign version under another link is the uniform `404` for plain, range, and conditional requests; the log names no publication or secret |
| `file_limits` | with `maxFiles` raised to 600 in the limits document: `check --server` accepts a 513-file bundle, `publish --public` uploads it, and the root and the last file answer `200`; a server with the default limit refuses the same bundle with `limit_exceeded` (exit 4) before any reservation, and the listing stays empty. A reservation and a version detail larger than an ordinary JSON response (1500 files with long paths), more files than the client accepts (8193, refused before any request), a file count exactly at the server's limit, the download of such a version, the single capability request, the comparison coming before an update's deletion schedule, and a server that predates the route are covered against the stub in `etalink-cli` `tests/capabilities.rs` and `tests/download.rs`. The point read a file transfer uses (`get_upload_file`: ownership, scope, an undeclared or foreign file identifier, expiry) is covered in db `tests/uploads.rs` `one_declared_file_is_read_without_the_rest_and_under_the_same_checks`, and the inventory cache in the unit tests of db `sqlite/inventory_cache.rs`. No test asserts a time: `tests/bench` measures the scaling and is run by hand ([`BENCHMARKS.md`](BENCHMARKS.md)); with only `max_files = 600` in a `[limits]` table, the capability report shows 600 and the other limits at their defaults, and `check --server` accepts the 513-file bundle |
| The `[limits]` table (beyond `startup` and `file_limits`) | server `settings` unit tests (a table overrides only the keys it names, an empty table is the defaults, a violation names the table key, contract names are replaced only as whole words, `server.limits` and `[limits]` together are refused even with `--limits`, `--limits` wins over a table, the table survives rendering); `tests/config_cli.rs` `check_validates_the_limits_table_like_startup` (also a limits document that names one limit) and `init_force_keeps_the_limits_table` |
| The NixOS module and the deploy recipes (no e2e suite of their own) | `checks.<system>.nixos-module` ([`nix/test.nix`](../nix/test.nix)), two VMs. With the module: the declared credential works and a wrong one is refused; `limits.max_files = 600` is reported with the other limits at their defaults; a sandboxed link is served through Caddy and a `POST` to it gets `405`; a `--mode direct` publication redirects to a host under the site domain and that host serves it; after a restart the credential still works (provisioning with `--if-missing` repeats safely) and both artifacts are listed; `etalink-admin storage check` succeeds as root and fails for another user; switching to a specialisation that marks a credential `revoked` makes it refused while the other keeps working, and `credentials list` shows exactly that one revoked; the cleanup timer exists and a pass leaves the listener running with the artifacts in place. Without the module (`plain`): the unit files of `deploy/systemd` installed into `/run/systemd/system`, the binaries under `/usr/local/bin`, `storage check` and provisioning to standard output as the service account (the secret file holds at least 32 bytes), a publish served by the public listener, the cleanup unit restarting the listener, the documented revocation (stop, list, revoke by identifier, start) refusing the credential, `caddy validate` of `deploy/caddy/Caddyfile`, and `cloudflared tunnel ingress validate` and `ingress rule` of `deploy/cloudflared/config.yml` (the share host, a site host, and the catch-all). Not covered: S3 or R2 storage, a real ACME certificate, a tailnet address, a real Cloudflare tunnel. |
| `credentials` (e2e) | `credentials list` names four credentials with namespace and scopes and no secret; `credentials revoke --secret-from` reports the identifier and `changed: true`, revoking it again by identifier keeps the first `revokedAt` and reports `changed: false`, the list shows the time, and after a restart the revoked credential gets `unauthorized` while another still works; an unknown identifier or an unregistered secret exits 1, and 0 with `changed: false` under `--if-present` (the secret is not echoed); a malformed identifier exits 2 and a call without either flag fails; nothing is revoked along the way; on a data directory without a database `list` exits 2 and `revoke --if-present` succeeds, and the directory stays empty |
| Concurrent transfers (no e2e suite of their own) | server `tests/concurrent_transfers.rs`: every file of a reservation in flight at once (each body reads its first half while the others are open) and finalize commits each file's digest; a second transfer of the same file waits until the first is answered, and the record, the download, and its `ETag` describe the later bytes; finalize waits for two transfers in flight, not only one, and a transfer of the right length that arrives while finalize waits is refused with `409` and changes nothing; one transfer that fails halfway among concurrent ones leaves no record for that file, finalize refuses, the artifact and its stored files are `404`, and a resend completes it. Each of these fails when the matching lock is removed or made exclusive (checked by hand). Server `tests/uploads.rs` `finalize_waits_for_an_in_flight_replacement_and_commits_matching_bytes` keeps the single-file case. Against the stub (`etalink-cli` `tests/publish.rs`, which holds each transfer open for a fixed delay and counts overlap): the default overlaps transfers and never exceeds 8, `--transfers 3` never exceeds 3, every file is sent exactly once with its own bytes and finalize follows the last answer; `--transfers 1` and `ETALINK_TRANSFERS=1` send one at a time in declaration order; a server error on one transfer, or a wrong digest for one file, ends the publish with exit 4, no finalize, and no file sent twice; `0`, `17`, `-1`, a word, and an empty value are a usage error (exit 2) from the flag and from the variable, before any request. e2e `file_limits` publishes 513 files with the default. No test asserts a time; `tests/bench` measures the gain |
| Model weights and archives (no e2e suite of their own) | core `media` unit tests `model_weights_and_archives_are_named_by_their_leading_bytes` (each format, including the head of a real PyTorch ONNX export and a NumPy `.npz`) and `near_misses_of_model_formats_keep_their_other_type` (text with the same letters, wrong versions, out-of-range lengths, other protobuf, raw float weights); core `inventory` `model_and_archive_types_are_web_files_only`; server `tests/media.rs` `a_web_bundle_records_models_and_archives_by_content` (types from bytes behind `.bin` paths; a `file` artifact keeps an archive opaque), the entrypoint and `media` refusals, and raw weights still refused for `web`; server `tests/publications.rs` `a_published_model_is_a_download_its_page_can_fetch` (served type, attachment, `nosniff`, sandbox policy) |
| HTML recognition and served script types (no e2e suite of their own) | core `media` unit tests `html_is_recognized_by_the_sniffing_tag_list` (a page that opens with `<meta>` before `<title>`) and `markup_inside_code_or_data_does_not_make_a_page` (scripts, JSON, and CSS that hold markup in strings or comments keep their type; text that does not open with `<` is never HTML), `only_text_named_as_a_script_or_stylesheet_is_served_as_one` (the one path correction, shared by the server and `check`); cli `tests/capabilities.rs` `check_names_the_served_type_of_a_script_that_holds_markup` (`servedMediaType` in JSON and text) and `check_scans_a_page_larger_than_one_mebibyte_to_its_end` (a reference after 2 MiB of inlined script is checked); the browser suite (section 5): a script that holds markup runs as a script on a default-profile page in every engine |
| PMTiles and range reads on default-profile links (no e2e suite of their own) | core `media` unit tests (the PMTiles v3 head is `application/vnd.pmtiles`; text that opens with the same letters and version 2 do not match) and `inventory` `model_and_archive_types_are_web_files_only`; server `tests/media.rs` `a_web_bundle_records_models_and_archives_by_content` (behind a `.bin` path); server `tests/publications.rs` `a_published_tile_archive_is_read_by_range_from_its_page`: the preflight (`204`, allowed methods and header, no credentials), the served type and attachment, the exposed range headers, a range with a matching `If-Range` (`206`) and with another validator (the whole file), a refused preflight for `POST`, no method, another header, an unknown file, an unknown publication, and a bare segment, and `POST`, `PUT`, `DELETE`, `PATCH` on a file, the root, and a bare segment are the uniform `404` without `Allow`; `the_public_health_route_answers_get_and_head_and_404_otherwise` (`OPTIONS` and write methods on the public `/healthz` are the uniform `404` without `Allow`, since Caddy forwards `OPTIONS`); server `tests/data_viewer.rs` `if_range_is_evaluated_on_public_routes_and_refused_by_the_private_route` and `default_profile_publications_are_unchanged` (exposed range headers); the browser suite (section 5): four range reads of a PMTiles file from a sandboxed default-profile page, with `Content-Range` and `ETag` readable, in Chromium, Firefox, and WebKit |
| SVG images (no e2e suite of their own) | core `media` unit tests (`an_xml_document_with_an_svg_root_is_an_svg_image`, `other_xml_is_reported_as_a_type_no_kind_admits`, including a `>` or a subset hidden behind a quoted DOCTYPE literal) and `tests/bundle_validation.rs` (allowlist per kind, never an entrypoint); server `tests/media.rs` (`a_web_bundle_records_an_svg_image_by_content`, an SVG entrypoint never commits, `svg_outside_its_rules_fails_closed`) and `tests/publications.rs` `a_published_svg_image_is_served_with_a_policy_that_runs_nothing` (`GET`, `HEAD`, `304`, and a range all carry the script-free policy); `public.rs` unit test for both profiles; db `tests/link_preview.rs` (an SVG preview image never commits); the browser suite (section 5) |
| `trial` | `publish --update <live> --public --trial 1h`: a different artifact with `trial` and `trialOf`, an expiry and a scheduled deletion; the trial URL serves the new bytes under its own policy scope while the live URL still serves the old ones; the live artifact keeps its version, has no schedule and no expiry; the same command without `--trial` then updates the live URL; a credential without `delete` fails with `forbidden` and nothing is public. Against the stub (`etalink-cli` `tests/publish.rs`): no request path or body names the live artifact, the schedule is set after the commit and before the link, the flags not applied are named in a note, `--expires-in` without `--public` is accepted and reported as not applied, the note waits for the local checks, and `--temporary`, `--share`, `--visibility`, a malformed `--update`, and a zero duration are refused before any request; the e2e suite also asserts the text-mode note that the trial copy remains |
| `mcp` | `etalink mcp` against the real server: a public `etalink_publish` of a web bundle is fetched from the public listener, listed with `etalink_list`, and withdrawn with `etalink_make_private` (then `404`); stderr holds no secret, public URL, or local path. What a real agent (pi with a live model, in a bubblewrap sandbox) does through the adapter and through the CLI is checked outside `cargo test` by `tests/agent/run.sh`. With an upload-only credential and `--allow publish-public`, `etalink_publish` with `public` and `etalink_make_public` both fail with `forbidden` from the server, and the owner's listing shows nothing public. The protocol, confinement, gates, and cancellation are covered against the stub in `etalink-cli` `tests/mcp.rs`; see [`MCP.md`](MCP.md) section 7 |
| `setup` (no e2e suite of its own: it makes no request) | cli `tests/setup.rs`, with `HOME`, `CLAUDE_CONFIG_DIR`, and `PI_CODING_AGENT_DIR` pointed at temporary directories (the stub harness removes the two variables from every child): each agent's path (`antigravity` with `agy` alias deduplication, `claude`, `codex`, `pi`) and the `covered` rules for `pi` and project-scope `.agents/skills` sharing between `antigravity`, `codex`, and `pi`, human and JSON output, `unchanged` on a rerun, an edited file `kept` until `--force`, `--dry-run` writing nothing, `--project`, a symlinked `etalink` directory refused with and without `--force` (its target untouched, later shared agents not marked `covered`, the path only under `--verbose`), a symlinked `SKILL.md` replaced by `--force` without writing its target and with no temporary file left, a symlinked agent directory followed, the partial report before a failure, unknown and missing agents (no echo), `--print`, and the skill's frontmatter. The stub sees no request in any of them |
| `http_client` | the client's own contract: extra bytes after `HEAD`, `204`, and `304` are observed |

The sleeping tests wait until the server's own `expiresAt` or `deleteAfter` has passed (about
two seconds each), and its liveness checks run only while the server-reported deadline has not passed, so a scheduling delay cannot fail it. The `slow_clients` suite waits for the two-second limits and transfers a 32 MiB file; it takes about twelve seconds. Total e2e time is under thirty seconds.

Link previews are also tested below the e2e layer: `etalink-core` `tests/link_preview.rs`
(manifest members, description bound in characters, canonical and `file`-kind
rules), `etalink-db` `tests/link_preview.rs` (migration 0007 on a version 6
database, fingerprint, finalize with the exact PNG and JPEG media types),
`etalink-server` `tests/previews.rs` (configuration, stub, card, cache headers,
ended links, templates with a lying header or surplus data, in process), `config_cli.rs` (`check` validates the table, `init --force` keeps it or refuses, including for an existing file that does not load, `migrate --switch` keeps it), the `card` and `preview` unit tests (renderer, title sizes, the tallest text, font files, a glyph wider than the text box, extreme style values, text box bounds measured on the drawn pixels including glyphs with ink beyond their advance, the clip, the `wants_stub` rules (a browser navigation wins, other fetch metadata on an HTML root selects the stub, generic automation words and the crawler mark that a browser-like string needs, plain HTTP clients on HTML roots versus media and file roots, known preview fetchers and known readers, the order of the rules), the full stub tag set, the body links (one file, and every file of a generated index), the stub policy, the `Vary` value, the smaller of the two card encodings, cache bound, panicking renderer, the render bound when requests are dropped), the `fingerprint` unit test (a request without the new members keeps its older fingerprint), and `etalink-cli` `tests/publish.rs`
(flags, local checks, `previewImageUrl`; its origin and path rule, including tab, CR, LF, whitespace, backslash, and NUL variants, is a unit table in `visibility.rs`). Not exercised: an injected failure of the extra publication read behind `previewImageUrl` (the field is then omitted), a real platform
crawler or platform card cache, any `User-Agent` token beyond the listed ones,
rendering load beyond the unit tests of the cache and the render gate, and
visual quality of the card (sample cards were looked at by hand), and a font file crafted to be costly to outline (a configured font file is trusted operator input).

The data-viewer profile is also tested below the e2e layer: `etalink-core`
`tests/presentation_profile.rs` (manifest member, unknown values, kinds,
`null`, the profile's allowlist) and the `parquet`, `profile`, and `media`
unit tables (container boundaries, chunking of the trailer check, exact profile
names, `PAR1` only with a binary head); `etalink-db` `tests/profile.rs`
(migration 0008 on a version 7 database, commit and publication round trip,
every approval point, fingerprint conflicts, an unknown stored profile fails
closed) and the `fingerprint` unit test (a request without the member keeps its
older fingerprint); `etalink-server` `tests/data_viewer.rs` (capabilities and
their secrecy, admission, every footer failure leaves nothing recorded, `PARE`,
misleading names, the stable `307`, the policy, the full range, `If-Range`, and
`HEAD` matrices, a dropped response, the preflight, the update race, pinned
links, guessed, foreign, malformed, and encoded versions, withdrawal, expiry,
deletion, a non-canonical segment, default-profile publications unchanged, a
disabled profile answers `503` everywhere, the link-preview stub), `config_cli`
(`storage check` and `init --force` with `presentation_profiles`), and the
`parquet_body`, `download` (`If-Range` parsing), and `lib` (build revision)
unit tests; `etalink-cli` `tests/capabilities.rs` (the report and its
sanitizing, an older server, negotiation before any side effect including an
`--update` deletion schedule, a legacy manifest makes no extra request, `check`
locally and with `--server`) and the `check` reference-scanner tables.

`http_client` is not a product test: it shows that the raw client records bytes a server sends after a `HEAD`, `204`, or `304` head, so the `body.is_empty()` assertions in the other suites can fail.

Binary lookup, in order: `ETALINK_SERVER_BIN` and `ETALINK_BIN`; otherwise
`target/<profile>/`, after one `cargo build -p etalink-server -p etalink-cli`
when the binaries are missing or older than a source file.

## 2. Nix checks

`flake.nix` builds one `tests-<crate>` check per crate from a source tree limited to
that crate's dependency closure, so the Nix store caches each independently, and an
`e2e` check that runs the same suite against the already-built package. See
[`DEVELOPMENT.md`](DEVELOPMENT.md) for the outputs and the cache rules.

## 3. Unit tests that remain

| Crate | Before | After | Moved to `tests/` |
| --- | --- | --- | --- |
| `etalink-core` | 79 | 37 | 0 |
| `etalink-db` | 20 | 9 | 3 |
| `etalink-store` | 33 | 16 | 2 |
| `etalink-server` | 60 | 35 | 8 |
| `etalink-cli` | 93 | 31 | 0 |

The kept tests are listed per crate below, after the removed ones.

## 4. Removed unit tests and their covering tests

Test names are `module::name` for unit tests and `tests/<file>.rs` plus the test
name for integration tests. "e2e" means a test in `crates/etalink-e2e/tests/`.

### etalink-core (79 -> 37 unit tests)

Removed:

| Removed unit test | Covered by |
| --- | --- |
| `auth::namespace_comparison_is_exact` | db `tests/namespace.rs` `a_namespace_superset_is_a_different_namespace`, `a_namespace_label_is_never_normalized_by_the_store`; e2e `private_flow::another_namespace_sees_nothing_and_can_change_nothing` |
| `auth::scopes_are_checked_by_membership_only` | db `tests/credentials.rs` `an_upload_only_credential_cannot_read_delete_or_list` (and the read-only and delete-only variants); server `tests/auth.rs` `every_private_route_requires_its_scope`; e2e `private_flow::scopes_limit_what_a_credential_can_do` |
| `dto::health_response_is_minimal_and_stable` | server `tests/contract.rs` `health_is_liveness_only`; e2e `wire_contract::health_is_liveness_only_and_errors_use_one_envelope` |
| `dto::finalize_response_serializes_the_documented_fields` | server `tests/uploads.rs` `publish_cycle_commits_one_immutable_version` (no `shareUrl`); e2e `wire_contract::the_upload_protocol_over_raw_http` |
| `dto::version_detail_omits_absent_entrypoint` | e2e `wire_contract::a_file_artifact_has_no_entrypoint_and_is_listed_with_its_public_state` |
| `dto::response_enums_use_lowercase_wire_values` | e2e `wire_contract` (`pending`, `private`, `public`, `active`, `tombstoned` read off the real server) |
| `dto::create_upload_request_rejects_unknown_fields`, `dto::declared_file_rejects_unknown_fields` | core `tests/bundle_validation.rs` `unknown_members_are_refused` (request member, manifest members, client-supplied `mediaType`); server `tests/uploads.rs` `manifest_and_path_failures_use_the_documented_codes`; e2e `wire_contract::the_upload_protocol_over_raw_http` |
| `error::codes_have_stable_wire_spelling`, `error::envelope_is_camel_cased_json_with_a_schema_version` | e2e `wire_contract` `assert_envelope` (exact keys, code strings); every `Run::failed` in the e2e suites |
| `error::unsupported_error_names_the_feature_and_the_build` | e2e `private_flow::without_a_public_listener_publishing_a_link_is_unsupported_and_creates_nothing` (asserts the message) |
| `hex::round_trips_lowercase_hex`, `hex::decode_rejects_every_deviation` | core `ids::parsing_rejects_every_deviation_without_normalizing` and `inventory::digest_parsing_rejects_other_algorithms_and_case`; fs_store digest round trips |
| `ids::parses_the_documented_format`, `ids::generated_identifiers_are_distinct_and_well_formed` | e2e (identifiers from the real server are `art_`/`ver_`/`pub_` plus 32 hex characters and distinct across artifacts); remaining `ids` parse tables |
| `inventory::digest_displays_and_round_trips_through_json` | store `tests/fs_store.rs` (`stored.sha256 == digest(data)`); e2e `wire_contract` (`sha256:` plus 64 hex) |
| `inventory::inventory_totals_and_lookup`, `inventory::inventory_entries_serialize_with_camel_case_fields` | server `tests/downloads.rs` (file lookup by id); e2e `wire_contract` (`fileId`, `path`, `sizeBytes`, `mediaType`, `sha256`) |
| `limits::conservative_defaults_are_valid_and_below_the_ceiling`, `a_zero_limit_is_rejected`, `a_permissive_limit_is_rejected`, `relational_violations_are_rejected`, `config_json_rejects_unknown_fields` | the remaining table tests `every_limit_must_be_positive`, `every_limit_must_stay_below_the_absolute_ceiling`, `every_relational_rule_is_enforced`, `configuration_json_is_typed_and_never_clamped`; `tests/bundle_validation.rs` `limits_configuration_is_typed_and_never_clamped`; every test that starts on the defaults |
| `manifest::decodes_the_documented_manifest_example`, `rejects_unknown_fields_including_future_policy_fields`, `rejects_unknown_kinds`, `rejects_unsupported_schema_versions`, `entrypoint_is_optional_on_the_wire`, `parse_kind_accepts_only_lowercase_supported_kinds`, `document_validation_rejects_unknown_members`, `document_validation_reports_unsupported_kinds`, `document_validation_rejects_invalid_schema_versions`, `document_validation_bounds_the_document_size`, `shape_requires_an_entrypoint_exactly_for_web_and_media`, `shape_applies_the_canonical_entrypoint_rules` | `tests/bundle_validation.rs`: `unknown_members_are_refused`, `unsupported_kinds_are_never_downgraded` (also `parse_kind`), `schema_version_must_be_one`, `entrypoint_must_be_present_and_declared`, `over_long_paths_entrypoints_and_titles_exceed_limits` (manifest and entrypoint bytes), `traversal_is_refused_without_normalization` (entrypoint), `reserved_namespace_paths_are_refused`, `valid_bundles_are_accepted_with_their_declared_shape`; e2e `local_inputs::manifests_are_generated_from_the_input_or_validated_when_supplied` |
| `paths::accepts_canonical_paths`, `rejects_traversal_and_dot_segments`, `rejects_separator_and_encoding_ambiguity`, `rejects_control_bytes_nul_and_non_ascii`, `rejects_reserved_first_segments`, `enforces_the_configured_byte_bounds` | `tests/bundle_validation.rs`: the same tables through `validate_upload_request` (`traversal_…`, `encoded_and_escaped_forms_…`, `absolute_and_platform_paths_…`, `dot_and_empty_segments_…`, `control_bytes_and_nul_…`, `reserved_namespace_paths_…`, `over_long_paths_…`). Inputs that only the unit tests had (`a:#b`, U+202E, `a?b`, `a#b`, `a"b`, `a'b`, `.Activate/x`) and the accepted canonical paths moved into those tables and the new `canonical_paths_are_accepted_unchanged` |
| `time::now_is_after_the_epoch` | e2e `expiry::a_link_with_a_two_second_expiry_stops_being_served` (`expiresAt` within seconds of the wall clock) |

Kept (table-driven pure parsers and validators): `auth` (namespace labels, scope wire spellings, secret redaction and bound), `dto` (publication request decoding, expiry bounds), `error::each_error_maps_to_its_code`, `ids` (strict identifier and idempotency-key parsing, serde), `inventory` (digest and media-type parsing, media allowlists, inventory validation, fail-closed lookup), `limits` (publication-expiry limit, zero, ceiling, relational, typed JSON), `manifest` (title rules, missing and mistyped members), `media` (the content-inspection tables, moved from `etalink-server` with the data-viewer profile, plus the Parquet magic), `net` (bind-address classes), `paths::sanitize_text`, `slug` (slugs and publication segments), `time` (negative seconds, serde).

### etalink-db (20 -> 9 unit tests; 3 moved to `tests/unimplemented.rs`)

Removed:

| Removed unit test | Covered by |
| --- | --- |
| `fingerprint::kind_tags_match_the_wire_representation` | db `tests/uploads.rs` `idempotent_replay_returns_the_stored_reservation_and_conflicts_on_other_input` (every kind is stored and replayed); the kept `fingerprint::every_field_participates` |
| `fingerprint::the_same_decoded_request_always_fingerprints_the_same` | db `tests/uploads.rs` `idempotent_replay_returns_the_stored_reservation_and_conflicts_on_other_input`; server `tests/uploads.rs` `idempotent_replay_returns_the_stored_reservation_and_conflicts_on_reuse`; e2e `wire_contract::the_upload_protocol_over_raw_http` (replay over TCP) |
| `sqlite::kind_text_matches_the_wire_representation` | db `tests/media_policy.rs` and `tests/uploads.rs` store and read back web, media, and file artifacts; `tests/schema.rs` `the_schema_rejects_foreign_keys_states_and_kinds_the_store_never_writes` |
| `sqlite::scopes_round_trip_and_reserved_scopes_parse_but_are_never_required` | db `tests/credentials.rs` `a_seeded_credential_authenticates_with_its_namespace_and_scopes`, `reserved_scopes_authenticate_but_grant_nothing` |
| `schema::the_declared_schema_version_is_the_newest_migration`, `schema::every_migration_is_named_and_non_empty` | db `tests/schema.rs` `opening_twice_is_idempotent_and_the_database_uses_wal`, `a_database_from_a_newer_schema_version_is_refused` (every migration runs on every open) |
| `secrets::generated_secrets_carry_256_bits_and_are_distinct` | db `tests/credentials.rs` `generated_secrets_are_os_random_and_distinct` |
| `uploads::declared_bytes_total_exactly` | db `tests/quota.rs` `admission_is_bounded_by_the_credential_byte_quota`, `finalization_retains_bytes_and_release_returns_them`; `tests/uploads.rs` `a_reservation_is_bounded_by_bytes_and_file_slots` |

Moved to the crate's `tests/` directory (public API only): the three `unimplemented` tests (`authentication_fails_closed_for_every_secret`, `every_operation_fails_closed`, `the_trait_object_is_usable_by_the_server`) are now `tests/unimplemented.rs`.

Kept: `fingerprint::every_field_participates` and `the_encoding_is_unambiguous_across_field_boundaries` (collision resistance of the idempotency fingerprint), `sqlite::upload_states_parse_and_unknown_values_fail_closed` and `stored_helpers_fail_closed_on_malformed_values` (fail-closed decoding of stored values, unreachable through the public API), `publications::a_lookup_waiting_for_a_connection_judges_expiry_once_it_has_one` (needs the private connection pool), `uploads::an_update_waiting_for_the_write_lock_judges_the_deletion_once_it_has_it` (holds the private write lock across a scheduled deletion), `secrets::hashing_is_sha256_of_the_secret_text` and `constant_time_comparison_accepts_only_equal_digests` (credential primitives), `uploads::requests_are_bounded_and_never_normalized` and `expiry_is_inclusive_and_final` (limit and clock tables).

### etalink-store (33 -> 14 unit tests; 2 moved to `tests/unimplemented.rs`)

Removed:

| Removed unit test | Covered by |
| --- | --- |
| `cleanup::referenced_sets_are_exact`, `closures_are_reference_checks`, `targets_name_their_key` | store `tests/cleanup.rs` `referenced_objects_are_never_removed`, `expired_unreferenced_objects_are_removed`, `abandoned_multipart_uploads_are_aborted_but_fresh_ones_survive`; db `tests/cleanup.rs` |
| `digest::accumulates_digest_and_length` | store `tests/fs_store.rs` `put_head_range_and_delete_round_trip` (`stored.sha256` equals an independent SHA-256) |
| `digest::rejects_transfers_past_the_declared_size`, `tapped_stream_stops_at_the_bound` | store `tests/fs_negatives.rs` `a_stream_past_the_configured_maximum_is_aborted_with_nothing_left`, `a_long_transfer_is_rejected_even_when_it_names_a_matching_prefix` (filesystem adapter, which counts bytes with `DigestWriter`); the kept `s3::request_bodies_stop_at_the_declared_bound` (`TapState` and `TappedStream`, used by the S3 adapter only) |
| `digest::rejects_short_and_mismatched_transfers`, `tapped_stream_reports_a_short_transfer` | replaced by `s3::a_request_body_that_ends_short_is_a_failed_transfer` and `s3::a_request_body_with_the_wrong_digest_is_a_failed_transfer`, which drive `sdk_body` (`TappedStream` over `TapState`) and `finish_acknowledged`, and fail if `TapState::complete` stops checking length or digest. The filesystem tests `a_short_transfer_is_rejected` and `a_digest_mismatch_is_rejected` cover the filesystem adapter, which does not use `TapState` |
| `fs::publication_renames_synchronously_and_keeps_no_staging_file`, `fs::a_failed_publication_removes_its_staging_file` | store `tests/fs_negatives.rs` `a_publication_that_cannot_rename_leaves_no_staging_file`, `a_part_publication_…`, `a_completion_publication_…`; `tests/fs_store.rs` round trips |
| `limits::accepts_consistent_configuration`, `limits::service_limits_map_to_adapter_limits` | every filesystem test builds `StoreLimits`; the service defaults are table-tested in core `limits`; the kept `limits::rejects_permissive_and_inconsistent_configuration` |
| `object::version_file_keys_are_built_only_from_identifiers` | store `tests/fs_store.rs` `objects_land_below_the_objects_directory_only`, `a_client_supplied_path_is_never_a_storage_key` |
| `object::prefix_containment_is_literal` | store `tests/fs_store.rs` `listing_pages_objects_in_ascending_key_order`; `tests/cleanup.rs` listing tests |
| `object::expectations_are_explicit_about_size_and_digest` | store `tests/fs_store.rs` `put_accepts_a_declared_size_without_a_digest`; `tests/fs_negatives.rs` digest tests |
| `s3::accepts_explicit_configuration` | store `tests/s3_config.rs` `reusable_configuration_is_accepted_and_exposes_only_what_was_configured` |

Moved to the crate's `tests/` directory: `unimplemented::every_operation_fails_closed` and `the_placeholder_error_names_the_missing_feature` are now `tests/unimplemented.rs`, and `object::multipart_identifiers_are_bounded` is now `tests/fs_negatives.rs` `multipart_upload_identifiers_are_bounded` (empty, at the bound, one over).

Kept: `limits::rejects_permissive_and_inconsistent_configuration`; `object` key, prefix, and range tables (`keys_reject_client_supplied_strings`, `keys_reject_oversized_text`, `prefixes_are_directory_only`, `ranges_reject_inverted_and_overflowing_bounds`); all other `s3` tests, because the S3 adapter has no offline end-to-end coverage (`tests/s3_live.rs` needs a provider): endpoint, region, bucket, and credential validation tables, staging-key mapping, credential redaction, and the request and response body bounds, now including short and digest-mismatched request bodies.

### etalink-server (60 -> 35 unit tests; 8 moved to `tests/transfer.rs`)

Removed:

| Removed unit test | Covered by |
| --- | --- |
| `body::a_stalled_body_is_cut_off_at_the_deadline` | server `tests/uploads.rs` `a_transfer_that_stalls_past_the_upload_deadline_is_rejected`; the kept `body::a_transfer_that_drips_past_the_deadline_fails` |
| `body::a_body_at_the_bound_is_accepted` | server `tests/uploads.rs` (every upload is read through the bounded reader), `an_oversized_request_body_is_refused_without_echoing_it`; e2e `wire_contract::the_upload_protocol_over_raw_http` |
| `body::an_empty_body_is_required_where_documented` | server `tests/uploads.rs` `finalize_rejects_a_body` |
| `body::a_transfer_inside_the_deadline_is_untouched` | every successful upload in server `tests/uploads.rs` and the e2e suites |
| `config::loopback_addresses_are_accepted`, `wildcard_lan_and_public_addresses_are_refused`, `the_public_listener_binds_loopback_only` | e2e `startup::a_private_listener_outside_loopback_and_tailnet_is_refused` and `the_public_listener_binds_loopback_with_an_https_origin` (the real binary refuses each address, with a running control); core `net` tables |
| `data_lock::excludes_another_owner_and_releases_on_drop` | server `tests/operations.rs` `listener_excludes_listener_provisioning_and_cleanup_processes`; e2e `public_links::public_links_and_private_state_survive_a_server_restart` (the lock is released after SIGKILL) |
| `download::a_single_bounded_range_is_parsed` | server `tests/downloads.rs` `a_single_bounded_range_is_answered`; e2e `public_links::a_public_link_serves_files_under_a_sandboxing_policy` and `wire_contract` (206 with `Content-Range`) |
| `download::unsatisfiable_ranges_are_416_and_oversized_ranges_are_413` | server `tests/downloads.rs` `malformed_unsatisfiable_and_multi_part_ranges_are_rejected`, `a_range_above_max_range_bytes_is_refused_but_a_full_download_is_not`; e2e `wire_contract` (416) |
| `download::chunking_splits_a_range_without_overrunning_it` | server `tests/downloads.rs` `a_file_larger_than_one_storage_range_downloads_completely` |
| `error::unauthorized_responses_carry_the_challenge_and_restricted_headers`, `other_failures_do_not_advertise_a_challenge` | e2e `wire_contract` `assert_envelope` (`Cache-Control: private, no-store`, `nosniff`, and `WWW-Authenticate` exactly on 401); server `tests/auth.rs` |
| `error::a_pinned_status_wins_over_the_code_mapping` | server `tests/downloads.rs` (416 pinned over `invalid_request`) |
| `lib::conservative_defaults_are_valid_and_the_ports_are_wired` | every server test builds `AppState` with the defaults |
| `public::the_policy_sandboxes_without_same_origin_and_confines_loads` | server `tests/publications.rs` `a_published_page_is_served_inside_the_sandbox`; e2e `public_links` `assert_isolation_headers` on every public response: `sandbox` first, no `allow-same-origin`, `allow-forms`, `allow-popups`, or `allow-top-navigation`, every fetch directive present, and no `*` anywhere in the policy |
| `settings::configurations_round_trip_through_render` | server `tests/config_cli.rs` `init_writes_a_private_configuration_and_checks_it` |

Moved to the crate's `tests/` directory (public API of `etalink_server::transfer`): all eight `transfer` tests (`sync_copies_skips_and_prunes`, `verify_rejects_same_length_content_mismatch_before_repair`, `sync_repairs_corruption_and_skips_identical_content_on_rerun`, `sync_and_verify_handle_empty_and_exact_chunk_boundary_objects`, `sync_propagates_short_source_reads`, `sync_propagates_target_head_errors`, `verify_marks_short_target_reads_as_mismatched`, `verify_propagates_storage_read_errors`) are now `tests/transfer.rs`.

Kept: `auth` (bearer-header parsing table and secret bound), `body` (`Content-Length` as a hint, agreement of repeated lengths, a drip past the deadline, a stall between chunks, a whole body that does not arrive), `serve` (the stalled-write guard on a paused clock: a peer that never reads, a peer that reads slowly, and a connection with nothing to write), `config` (tailnet private bind, public base-URL normalization table, relative paths, invalid limits), `data_lock` (symlink and permission refusals), `download` (range-parser table, range resolution with overflow, entity-tag lists), `error::every_code_has_a_documented_status`, `lib::invalid_limits_prevent_state_construction`, `public` (served-type correction, attachment encoding, HTML and URL escaping, extension), `routes` (upload-body bound, single idempotency key), `card` (renderer: valid 1200x630 PNG, hostile and long text, determinism, template decoding), `preview` (bot-token table, `/og/` path matching, cache byte bound, shared cached bytes, entity tag, panicking renderer, image URL rule, stub escaping), `settings` (inline-secret refusal, misplaced keys, R2 endpoint derivation, systemd, file, and command credentials).

### etalink-cli (93 -> 31 unit tests)

Removed:

| Removed unit test | Covered by |
| --- | --- |
| `client::request_urls_are_joined_onto_the_endpoint` | cli `tests/publish.rs` `a_single_file_publishes_privately_and_prints_only_identity` (request path and `Authorization: Bearer` header on every stub request); every e2e test |
| `client::a_credential_in_server_text_is_removed` | cli `tests/cli.rs` `a_credential_echoed_by_the_server_is_redacted` |
| `client::idempotency_keys_are_random_and_well_formed` | cli `tests/publish.rs` `a_single_file_publishes_privately_and_prints_only_identity` (the key is wire-legal); e2e `wire_contract::the_upload_protocol_over_raw_http` (the real server accepts it); every e2e publish |
| `client::declared_files_encode_as_camel_case` | cli `tests/publish.rs` (`sizeBytes`, `path` in the create body); every e2e publish against the real server |
| `client::streaming_a_file_sends_exactly_the_declared_bytes_and_digests_them` | cli `tests/publish.rs` (`put.body`, `content-length`, digest verified against the stub's own SHA-256); e2e `private_flow::private_publish_list_inspect_download_delete` (bytes round trip) |
| `cli::the_documented_commands_and_flags_parse` | every CLI stub test and e2e command |
| `credential::a_world_readable_credential_file_is_refused` | cli `tests/cli.rs` `a_world_readable_credential_file_is_refused`, `a_credential_file_in_owner_only_mode_is_used_and_never_printed` |
| `diagnostics::paths_are_hidden_unless_verbose` | cli `tests/cli.rs` `local_paths_appear_only_under_verbose`, `json_errors_carry_no_token_and_no_absolute_path`; e2e `private_flow` (the download result carries no local path) |
| `download::a_single_file_destination_is_the_output_name_in_its_parent`, `a_bundle_destination_keeps_the_inventory_parents`, `a_bare_output_name_uses_the_current_directory` | cli `tests/download.rs` `a_single_file_version_is_written_to_the_output_path`, `a_multi_file_version_is_written_under_the_output_directory`; e2e `private_flow` (nested `data/rows.json` round trip) |
| `download::the_served_inventory_is_validated_before_use` | cli `tests/download.rs` `an_inventory_path_that_escapes_is_refused_before_any_transfer`, `an_inventory_that_names_one_destination_twice_is_refused`; core `inventory_validation_is_closed_on_shape_and_limits` |
| `failure::human_detail_does_not_repeat_the_code`, `detail_failures_keep_their_reason_in_the_envelope`, `remote_envelopes_are_forwarded_and_sanitized` | cli `tests/inspect_delete.rs` `a_failure_envelope_is_forwarded_with_its_code` and `control_characters_in_a_server_error_message_never_reach_the_terminal` (a server error message with ESC, BEL, NUL, DEL, and NEL; the human and `--json` output of `inspect` and `delete` carry none of them and keep the readable text, the code, and the schema version); `tests/cli.rs` `json_errors_carry_no_token_and_no_absolute_path`; e2e `Run::failed` (code and message from the real server) |
| `manifest::an_html_file_generates_a_web_manifest_named_after_the_file` | cli `tests/publish.rs` `a_single_file_publishes_privately_and_prints_only_identity` (kind, entrypoint, title); e2e `local_inputs::manifests_are_generated_from_the_input_or_validated_when_supplied` |
| `manifest::an_unknown_kind_from_the_operator_is_unsupported`, `an_empty_title_is_refused_before_any_request`, `a_supplied_manifest_is_validated`, `an_unknown_manifest_field_is_refused`, `an_entrypoint_outside_the_declared_files_is_refused`, `a_directory_with_index_html_generates_a_web_manifest`, `a_directory_without_index_html_defaults_to_files`, `a_directory_that_cannot_infer_an_entrypoint_is_refused`, `generation_flags_are_refused_with_a_supplied_manifest`, `explicit_manifest_arguments_conflict_with_generation_flags`, `an_explicit_manifest_wins_over_the_directory_root` | e2e `local_inputs::manifests_are_generated_from_the_input_or_validated_when_supplied` (each case, against the real server, with exit codes and a check that nothing was created; `--title` and `--kind` are refused next to both an explicit `--manifest` and an implicit root `artifact.json`); cli `tests/publish.rs` `a_directory_without_artifact_json_publishes_as_a_web_bundle`, `a_directory_bundle_with_a_manifest_publishes_every_file`, `an_invalid_manifest_is_refused_before_any_request` |
| `publish::a_matching_stored_file_passes_verification`, `a_digest_mismatch_fails_the_upload` | cli `tests/publish.rs` `a_server_digest_mismatch_fails_the_publish_and_never_finalizes`, `a_server_length_mismatch_fails_the_publish_and_never_finalizes`; every successful publish |
| `publish::reserved_upload_and_artifact_identifiers_are_not_credentials` | asserted nothing about behavior (identifier formats are table-tested in core `ids`) |
| `report::*` (seven tests) | cli `tests/publish.rs` (`a_single_file_publishes_privately_and_prints_only_identity` asserts exactly three keys; `publish_public_uploads_then_prints_the_checked_url`; `publish_public_sends_the_expiry_and_prints_it`; `list_prints_artifacts_with_sanitized_titles_and_urls`), `tests/inspect_delete.rs` (`inspect_reports_the_artifact_detail`, `delete_reports_the_committed_tombstone`, and the new `a_server_title_cannot_inject_terminal_sequences_through_inspect`, which feeds `inspect` a title with escape, bell, NUL, DEL, and NEL characters), `tests/cli.rs` (`version_command_reports_the_wire_schema_version`), `tests/download.rs` (`paths`); e2e `private_flow` (publish keys, download result without local paths) |
| `safe_fs::regular_files_open_and_report_their_metadata`, `symlinks_are_refused_even_when_they_point_at_a_regular_file`, `a_swapped_path_is_refused_rather_than_read`, `directories_and_special_files_are_refused_as_inputs` | cli `tests/publish.rs` `symlink_fifo_and_device_inputs_are_refused_before_any_request`, `a_file_swapped_after_selection_is_refused_and_never_finalized`; e2e `local_inputs::unsafe_inputs_are_refused_and_nothing_reaches_the_server` (symlink without echoing its target, hidden file, device, directory without the flag) |
| `safe_fs::temporary_downloads_are_removed_unless_published` | cli `tests/download.rs` `a_short_response_is_refused_and_leaves_no_file`, `a_digest_mismatch_is_refused_and_leaves_no_file` |
| `safe_fs::publication_without_force_preserves_a_destination_that_appeared` | cli `tests/download.rs` `a_destination_created_during_the_transfer_is_preserved_without_force`, `force_replaces_a_destination_created_during_the_transfer` |
| `safe_fs::a_destination_component_swapped_for_a_symlink_is_refused` | cli `tests/download.rs` `a_directory_swapped_for_a_symlink_during_the_transfer_is_refused`, `a_directory_replaced_by_another_ordinary_directory_during_the_transfer_is_refused`, `a_replaced_ancestor_of_a_missing_parent_prefix_is_refused` |
| `safe_fs::a_symlinked_destination_root_is_refused` | e2e `private_flow::private_publish_list_inspect_download_delete` (a symlinked `--output` directory is refused with `invalid_request` "must be a directory", with and without `--force`, and nothing is written through it) |
| `safe_fs::an_existing_destination_is_kept_unless_forced`, `a_missing_destination_is_accepted` | cli `tests/download.rs` `an_existing_destination_is_kept_unless_forced`; e2e `private_flow` |
| `safe_fs::a_symlink_destination_is_refused_even_with_force` | e2e `private_flow::a_single_file_publishes_with_a_generated_manifest_and_downloads_identically` (a symlink destination is refused with `--force` and its target is untouched) |
| `selection::an_explicit_file_is_selected_with_its_opened_length`, `permissions_do_not_widen_selection` | every publish test (cli stub and e2e) |
| `selection::hidden_and_special_inputs_are_refused`, `a_directory_is_refused_without_the_explicit_flag`, `a_repository_looking_directory_is_refused_and_reported`, `a_symlinked_file_inside_a_directory_is_refused`, `an_unrepresentable_visible_name_is_refused_rather_than_skipped`, `a_non_utf8_name_is_refused`, `a_filesystem_root_or_the_home_directory_is_refused` | e2e `local_inputs::unsafe_inputs_are_refused_and_nothing_reaches_the_server` (each refusal with its error code and message, and an empty listing afterwards; the repository layout then publishes with `--allow-repository-layout`); cli `tests/publish.rs` `a_directory_needs_the_explicit_flag_and_a_clean_layout` |
| `selection::directory_walks_are_sorted_and_skip_only_unrepresentable_hidden_entries`, `a_secret_looking_name_is_warned_about_and_still_selected`, `the_manifest_in_a_directory_root_is_not_a_bundle_file` | e2e `local_inputs::hidden_and_secret_looking_files_in_a_bundle_are_warned_about_and_sorted` (sorted paths, `.DS_Store` skipped, `.env` kept and warned about, `credentials.json` warned about) and `manifests_are_generated_…` (`artifact.json` is not a bundle file); cli `tests/publish.rs` `a_hidden_file_inside_a_bundle_is_included_and_warned_about` |
| `selection::a_file_replaced_by_different_content_is_refused` | cli `tests/publish.rs` `a_file_swapped_after_selection_is_refused_and_never_finalized` (same-length substitution during the create request) |
| `visibility::a_requested_expiry_must_come_back` | cli `tests/publish.rs` `a_server_that_ignores_the_expiry_is_reported_as_a_failure`; e2e `expiry` suite |

Kept: `client` (a file shorter than declared, a file that grew after selection: races inside the streaming task), `cli` (`--json` detection after `--`, no command accepts a credential value, help names the exact variables), `credential` (secret parsing table, symlinked credential file), `diagnostics::sanitizing_removes_control_bytes_and_bounds_length`, `mcp::roots` (the table of lexical path rules, and a handle that is not the confined object: a swap that no public boundary can time), `download::an_output_without_a_name_or_parent_is_refused`, `duration` (duration and UTC tables), `failure` (exit-code table, bounded messages), `list::only_publication_urls_on_https_are_kept`, `manifest` (media-file generation, extension table, oversized manifest limit), `publish::link_sharing_flags_are_refused_with_unsupported_and_exit_three`, `safe_fs::temporary_creation_never_replaces_an_existing_file`, `setup::directories_follow_the_variables_and_refuse_relative_values` (the directory table, including a missing or relative `HOME`, which a test of the binary cannot set up safely), `selection` (the file-count limit while walking, a swapped path, a replaced length, the digest covering the whole content: time-of-check races that need internals), `settings` (endpoint tables), `usage`, `visibility` (public URL checks).

## 5. Browser and compatibility suites

Three suites run outside `cargo test` and `nix flake check`, because two need
a browser and one the binaries of an earlier revision. A missing browser
or tool makes them fail, never pass: every browser named on the command line
must pass for exit 0, so `run.sh chromium` runs the required target alone.

### Browser suite (`tests/browser`)

```bash
nix develop .#browser --command tests/browser/run.sh [chromium,firefox,webkit]
```

`suite.py` starts the real server and CLI with a disposable data directory, a
recording HTTP proxy in front of the public listener (every browser request
is recorded when it arrives and completed with its body bytes, and each sample
waits for the requests it contains to complete), a second recording proxy that
is the private API address the pages are given (with a control request that
proves it records), and a sentinel host that stands in for another host and
for a private management path. It writes
synthetic Parquet files with the DuckDB CLI (120,000 rows in 40 row groups, a
second version, a 21.9 MB file above `maxRangeBytes`, and a copy with a
corrupted footer), computes every expected result with the native CLI, and
publishes data-viewer bundles that carry the pinned DuckDB-WASM runtime and
Parquet extension from `DATA_VIEWER_RUNTIME`. Per browser it checks: landing on
the version route; every request inside it; DuckDB opening in a `blob:` worker;
four queries equal to native results, each in a fresh browser context, with
their bytes; the large file; isolation probes in the page, a worker, and a
nested worker (eval, `new Function`, string timers, WebAssembly, own range,
other publication, private listener with and without CORS, sentinel paths,
WebSocket, imports,
`importScripts`, `data:`/`blob:` modules, storage, cookies, HTTP-URL workers,
images, service workers, `SharedArrayBuffer`), with the proxies and sentinel
seeing none of the refused requests; the update race and the reload to the new
version; a reader failure on the corrupted file with the page and server
still up; the default profile's unchanged worker refusal and `eval`; four
range reads of a PMTiles file by a default-profile page (each `206` with the
expected bytes and a readable `Content-Range` and `ETag`, through the range
preflight); a script whose text holds markup loading and running as a script;
and an
SVG file that tries to reach the sentinel through an external image, a script
fetch, an image its script creates, and a navigation of its own document by
the script (no fetch directive governs a navigation, so it shows whether the
script ran at all): a default-profile page shows it as an image and nothing
reaches the sentinel, the file opened at its own URL is an `image/svg+xml`
document whose policy has no script or network source, nothing reaches the
sentinel, and the document stays at its URL, and the same file served by the
sentinel without a policy makes all four requests (the control).

Recorded 2026-10-17: Chromium 145.0.7632.6, Firefox 146.0.1, and WebKit 26.0
(Playwright 1.58 builds 1208, 1509, 2248): 120 of 120 checks in Chromium, which
adds the long-task check and its control, and 118 of 118 in the others. Known
engine defects are listed in the suite's `KNOWN_ENGINE_GAPS` and checked as
exactly that behavior (`docs/DATA_VIEWER.md` section 7). The measured
bytes and what they exclude are in `docs/DATA_VIEWER.md` section 7.

Recorded 2026-11-14 with the six SVG checks added, same browser builds: 126 of
126 checks in Chromium and 124 of 124 in Firefox and WebKit. In one of four
WebKit runs that day an existing check failed (`DuckDB-WASM instantiated in a
blob worker`, `RuntimeError: access to a null reference`); the two runs after
it passed, and the cause was not investigated.

Recorded 2026-11-20 with the range-read and markup-script checks added, same
browser builds: 128 of 128 checks in Chromium and 126 of 126 in Firefox and
WebKit.

### Direct site suite (`tests/browser/direct.sh`)

```bash
nix develop .#browser --command tests/browser/direct.sh [chromium,firefox,webkit]
```

`direct.py` starts the real server with `site_base_url =
"http://localhost:<public port>"` and `direct-v1` enabled, and publishes with
the real CLI (`--mode direct`): two direct sites and one sandboxed page from
the same fixture (`fixture/direct-site`), per browser. Each browser resolves
`<label>.localhost` to loopback by itself. Per browser it checks: the share
origin answers a direct file with `307` and the site origin serves it; a site
host has no share routes; the share link lands on the site origin, without a
sandbox; localStorage, IndexedDB, the Cache API, a cookie, a worker, a service
worker, WebAssembly, `SharedArrayBuffer`, and a range read of an own file all
work; `fetch`, an image, and a frame of a sentinel host, of the other site, of
the share origin, and of the sandboxed page are all refused, and the sentinel
receives nothing; a second visit finds the stored data; the other site starts
empty and every cookie is host-only; the sandboxed page still has an opaque
origin and no storage or workers; an update keeps the origin and its data; an
update to the sandboxed mode moves the link back to the share origin and
closes the site origin, and a direct update restores both; a withdrawal
closes the site origin.

It cannot check a cookie set for the parent domain: `localhost` is not a
registrable domain. Engine behaviour that differs is listed in
`ENGINE_LIMITS` and checked as exactly that behaviour.

Recorded 2026-11-15: Chromium 145.0.7632.6, Firefox 146.0.1, and WebKit 26.0
(Playwright 1.58 builds 1208, 1509, 2248): 59 of 59 checks in each. In WebKit
a Cache API entry written on the first visit is absent on the second (cause
not investigated); its other storage persists.

Server and CLI tests for the profile: `crates/etalink-server/tests/direct_sites.rs`
(13 tests), the `site_origin` and `config` unit tests, `tests/config_cli.rs`
(`check_validates_the_site_base_like_startup`,
`init_force_keeps_the_site_base_or_refuses`), and `etalink-cli`
`tests/capabilities.rs` (three `mode` tests). `etalink-e2e`
`tests/direct_sites.rs` runs the real binaries inside `cargo test`: startup
refuses the profile without a site base; `publish --mode direct` is redirected
from the share origin and served from its host without the sandbox; a site
host has no share route; other spellings of the host, two `Host` headers, and
the host of a sandboxed publication are the uniform `404`; an update keeps the
host, a sandboxed update closes it, and a withdrawal closes both origins; the
log names no publication; a server without the profile refuses the mode
before any upload.

### Compatibility suite (`tests/compat`)

```bash
nix develop .#browser --command tests/compat/run.sh
```

`run.sh` builds the baseline, the revision in `tests/compat/BASELINE`, unless
`OLD_PACKAGE` names a finished build of it. The suite stops before any check
when the old build already has the `capabilities` command.

`compat.py` runs the binaries of the baseline against this build's: the
new CLI against the old server (a legacy bundle publishes; a profile manifest
stops with exit 3, and a recording proxy shows that its only request was
`GET /v1/capabilities`; `capabilities` is unsupported;
`check --server` reports that the server predates capabilities), the old CLI
against the new server (a legacy bundle publishes; the old CLI refuses a
profile manifest locally, and the recording proxy shows no request; it inspects and downloads a
data-viewer version byte for byte), and one data directory used by both (the
new server migrates it and serves the old link with the same bytes and policy,
the root is not redirected, and the old server then refuses the directory).
The browser shell supplies Python; the default shell does not.
Recorded 2026-10-17 against `d27e00a6`: 22 of 22.
