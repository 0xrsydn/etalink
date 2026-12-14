# Development environment

Scope: how to build, format, lint, and test this workspace locally. It does not
describe deployment, and nothing here authorizes public ingress.

## 1. Pinned toolchain

Rust is not on the default `PATH`. Use the repository dev shell from the
repository root:

```bash
nix develop --command cargo test --workspace
```

| Component | Version | Source |
| --- | --- | --- |
| nixpkgs | `github:NixOS/nixpkgs/13043924aaa7375ce482ebe2494338e058282925` (nixos-26.05) | `flake.lock` |
| crane | locked in `flake.lock` | `github:ipetkov/crane` |
| rustc | 1.94.0 (2026-03-02) | `pkgs.rustc` |
| cargo | 1.94.0 | `pkgs.cargo` |
| clippy | 0.1.94 | `pkgs.clippy` |
| rustfmt | 1.8.0 | `pkgs.rustfmt` |
| sqlite | 3.51.2 (CLI, for inspection) | `pkgs.sqlite` |

The flake is at the repository root. The checkout is a colocated Git and
Jujutsu repository, so Nix reads it as a Git flake: it copies only files that Git
tracks, and `target/` and `.jj/` never enter the store. A secondary `jj
workspace` has no `.git`; use `nix develop "path:$PWD"` there, with
`CARGO_TARGET_DIR` outside the workspace (a `path:` flake copies the whole
directory), and run `nix flake check` on a committed revision through the main
checkout (`git+file://…?rev=<commit>`). Do not share one `CARGO_TARGET_DIR`
between two checkouts: cargo does not hash a workspace member's path, so their
builds overwrite each other. One consequence: a new
file is invisible to `nix build` and `nix flake check` until it is committed
(`jj new` or `jj commit`). The dev shell does not read sources, so `nix develop`
works either way.

Update inputs deliberately, not as a side effect:

```bash
nix flake update nixpkgs   # or: nix flake update crane
# then record the new revision in this file
```

No host or user-global configuration is changed: the shell exports only
`SSL_CERT_FILE`/`NIX_SSL_CERT_FILE` for cargo's HTTPS downloads.

### Nix outputs

| Output | Content |
| --- | --- |
| `packages.<system>.default` (`etalink`; `artifact-sharing` is the same package under its former name) | `bin/etalink-server` and `bin/etalink`, built with crane, plus the links `bin/artifact-server` and `bin/artifact` for callers from before the rename. Dependencies build in a separate cached derivation. |
| `checks.<system>.package` | The package output above, built as a check. |
| `checks.<system>.clippy` | `cargo clippy --workspace --all-targets -- -D warnings`. |
| `checks.<system>.doc` | `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items`: a broken intra-doc link, or a public doc that links to a private item, fails the check. |
| `checks.<system>.fmt` | `cargo fmt --check`. |
| `checks.<system>.audit` | `cargo audit` on `Cargo.lock`, against the RustSec database pinned by the `advisory-db` flake input. A known vulnerability fails the check. Warnings (unmaintained or unsound crates) are printed and do not fail it. |
| `checks.<system>.deny` | `cargo deny check bans licenses sources` under `deny.toml`: every dependency licence is on the allow list, no requirement is a wildcard, and every crate comes from crates.io. |
| `checks.<system>.tests-etalink-{core,db,store,server,cli,props}` | `cargo test -p <crate>` for one crate, on a source tree that holds only that crate and the workspace crates it depends on (read from the manifests). Each is cached by the Nix store on its own. |
| `checks.<system>.e2e` | The `etalink-e2e` suite, run against the binaries of the already-built `package` through `ETALINK_SERVER_BIN` and `ETALINK_BIN`. It compiles only the e2e crate. |
| `checks.<system>.nixos-module` | Two VMs ([`nix/test.nix`](../nix/test.nix)): the NixOS module (credentials, revocation through a specialisation, `[limits]`, Caddy with its internal CA, a direct site, `etalink-admin`, the cleanup pass), and the plain recipe of [`DEPLOYMENT.md`](DEPLOYMENT.md) (the `deploy/systemd` units, the documented provisioning and revocation, `caddy validate`, `cloudflared tunnel ingress validate`). Every NixOS test needs the `kvm` system feature on Linux, in the pinned nixpkgs also for systemd-nspawn containers (which need `uid-range` too), so this check needs a host with KVM. |
| `nixosModules.etalink` (`default`) | `services.etalink`; see [`NIXOS.md`](NIXOS.md). |
| `devShells.<system>.default` | The toolchain above. |
| `devShells.<system>.browser` | The default shell plus Python 3 with Playwright (1.58.0, driver 1.58.2) and its pinned browsers (`playwright-driver.browsers`: Chromium build 1208, Firefox 1509, WebKit 2248), the DuckDB CLI (1.5.1), and `DATA_VIEWER_RUNTIME`: DuckDB-WASM 1.32.0, its signed Parquet extension for DuckDB 1.4.3, and Apache Arrow 17.0.0, fetched by Nix with pinned digests. Not used by any check. |
| `devShells.<system>.bench` | The default shell plus `oha` (1.14.0, the load generator), Caddy (2.11.2, the static file server the benchmark compares against), and Python 3. Not used by any check. See [`BENCHMARKS.md`](BENCHMARKS.md). |
| `formatter.<system>` | `nixfmt`. |

Cache granularity: every `tests-*` check shares the dependency-only `cargoArtifacts`
derivation, which depends on the manifests and `Cargo.lock` alone. A crate's test
check is rebuilt only when that crate, a crate it depends on, the root manifest,
or `Cargo.lock` changes: an edit in `etalink-cli` leaves `tests-etalink-core`,
`-db`, `-store`, and `-server` cached, and an edit in `etalink-core` reruns every
dependent. `package` is built without the e2e crate, so editing an e2e test reruns
only `e2e` (and `clippy`, `doc`, and `fmt`, which read the whole tree). `e2e` reruns
whenever the package changes. Run one check with
`nix build .#checks.x86_64-linux.tests-etalink-core`.

The infrastructure repository consumes `packages.<system>.default` as a flake
input. For local development there, override the input with this checkout:
`--override-input artifact-sharing path:/path/to/etalink` (the input keeps
whatever name that repository gave it).

## 2. Declared minimum Rust version

`rust-version = "1.94.0"` in `Cargo.toml`, with `edition = "2024"` and
`resolver = "3"`: the pinned toolchain above. It was raised from 1.88 when
`aws-sdk-s3` moved to 1.137.0, so that `aws-smithy-json` reaches 0.62.7
(CVE-2026-18140). Do not lower it without building with that toolchain.

## 3. Commands

Run from the repository root:

```bash
nix develop --command cargo build --workspace
nix develop --command cargo fmt --all -- --check
nix develop --command cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" nix develop --command cargo doc --workspace --no-deps --document-private-items
nix develop --command cargo test --workspace            # unit, integration, and e2e
nix develop --command cargo test -p etalink-core       # one crate
nix develop --command cargo test -p etalink-e2e        # only the end-to-end suite
nix flake check          # the same checks in the Nix build sandbox
```

Two suites run outside `cargo test` and `nix flake check`, because they need
a browser or the binaries of another revision:

```bash
nix develop .#browser --command tests/browser/run.sh             # chromium,firefox,webkit
nix develop .#browser --command tests/browser/direct.sh          # direct-v1, same browsers
nix develop .#browser --command tests/compat/run.sh              # builds its own baseline
```

See [`TEST_STRATEGY.md`](TEST_STRATEGY.md) section 5. Both write a JSON result
file under `target/` and exit non-zero when a required check fails.

The benchmark is separate again, because it measures time and passes or fails
nothing:

```bash
nix develop .#bench --command tests/bench/run.sh --compare tests/bench/baseline.json
```

See [`BENCHMARKS.md`](BENCHMARKS.md). What publishers and visitors experience on
a deployed server is measured separately, by `tests/eval/run.sh`; see
[`EVAL.md`](EVAL.md). What a real agent does with Etalink, through `etalink mcp` and through
the CLI in a shell, is checked in a bubblewrap sandbox by
`tests/agent/run.sh`, which calls a model provider; see
[`MCP.md`](MCP.md) section 7.

`cargo test -p etalink-e2e` starts the real `etalink-server` and `etalink`
binaries. It takes them from `ETALINK_SERVER_BIN` and `ETALINK_BIN` when both are
set, and otherwise from the cargo target directory, running `cargo build -p
etalink-server -p etalink-cli` first when they are missing or older than a
source file. `ETALINK_E2E_NO_BUILD=1` skips that check. Each e2e test provisions
its own disposable data directory and loopback ports.

A failed e2e test prints every warning and error its server logged, then the
last lines of the log. To keep the whole log, set `ETALINK_E2E_LOG_DIR`: a
failed test copies it there as `<test name>.<n>.server.log`. The `e2e` flake
check sets the variable to `e2e-server-logs` in its build directory, which
`nix build .#checks.x86_64-linux.e2e --keep-failed` leaves on disk. Read a
failed check's output with `nix log <derivation>` before running the check
again: a later pass of the same derivation replaces that log. See
[`TEST_STRATEGY.md`](TEST_STRATEGY.md) for what each layer covers and which unit
tests exist.

Clippy must stay warning-free with `-D warnings`; the workspace denies
`unsafe_code` and warns on `missing_docs`.

Runtime smoke check with disposable state:

```bash
nix develop --command cargo build --workspace
DATA=$(mktemp -d /tmp/etalink.XXXXXX)
target/debug/etalink-server provision \
  --data-dir "$DATA" --namespace owner \
  --scope upload --scope read_private --scope delete --scope publish_public \
  --secret-file "$DATA/token"
target/debug/etalink-server --data-dir "$DATA" --bind 127.0.0.1:8787 \
  --public-bind 127.0.0.1:8788 --public-base-url http://127.0.0.1:8788 &
SERVER_PID=$!
trap 'kill "$SERVER_PID" 2>/dev/null || true; rm -rf "$DATA"' EXIT
curl -fsS http://127.0.0.1:8787/healthz
printf 'hello\n' >"$DATA/hello.txt"
ETALINK_TOKEN=$(cat "$DATA/token") target/debug/etalink \
  publish "$DATA/hello.txt" --title smoke --kind file --public --json
# open the printed url; then withdraw it:
ETALINK_TOKEN=$(cat "$DATA/token") target/debug/etalink make-private <artifactId>
```

The server refuses a private `--bind` outside loopback and the tailnet, and a
`--public-bind` outside loopback. `--public-base-url` must be `https`, except
`http` on a loopback host for local tests like this one. The CLI accepts only a
literal loopback or tailnet HTTP endpoint and disables redirects and ambient
proxies. Provisioning reserves stdout for the secret when
`--secret-file` is omitted; diagnostics use stderr.

Offline cleanup smoke check (never run while the listener is using the same data
directory):

```bash
target/debug/etalink-server cleanup --data-dir "$DATA" --limit 100
```

The listener, `provision`, and `cleanup` all acquire the persistent
`$DATA/.etalink-server.lock` through a non-blocking exclusive advisory lock
before opening SQLite or storage. The lock file remains after normal exit or a
crash; only the kernel lock represents ownership, so restart is not blocked by a
stale file. Unsafe lock paths or permissions and contention fail closed. Cleanup
requires an absolute data path, accepts limits 1 through 1000 (default 100), and
handles at most that many expired-upload candidates and that many tombstoned
artifact candidates in one pass. Failed candidates remain eligible and make the
command exit nonzero; its summary contains aggregate counts only. There is no
scheduler. Pass `--storage s3` to clean the S3 backend.

### Live S3 qualification (Garage and R2)

`crates/etalink-store/tests/s3_live.rs` runs only with `ETALINK_S3_LIVE=1`
and a disposable bucket. A throwaway single-node Garage is enough:

```bash
G=$(mktemp -d)
GP=$(nix build --no-link --print-out-paths nixpkgs#garage_1)
printf '%s\n' \
  "metadata_dir = \"$G/meta\"" "data_dir = \"$G/data\"" 'db_engine = "sqlite"' \
  'replication_factor = 1' 'rpc_bind_addr = "127.0.0.1:39901"' \
  "rpc_secret = \"$(openssl rand -hex 32)\"" '[s3_api]' 's3_region = "garage"' \
  'api_bind_addr = "127.0.0.1:39900"' > "$G/garage.toml"
"$GP/bin/garage" -c "$G/garage.toml" server &
GA="$GP/bin/garage -c $G/garage.toml"
$GA layout assign -z dc1 -c 1G "$($GA status | awk '/NO ROLE/ {print $1}')"
$GA layout apply --version 1
$GA bucket create artifact-test && $GA key create artifact-test-key
$GA bucket allow --read --write --owner artifact-test --key artifact-test-key
export ETALINK_S3_LIVE=1 ETALINK_S3_ENDPOINT=http://127.0.0.1:39900 \
  ETALINK_S3_REGION=garage ETALINK_S3_BUCKET=artifact-test \
  ETALINK_S3_ACCESS_KEY_ID=<key id> ETALINK_S3_SECRET_ACCESS_KEY=<secret>
nix develop --command cargo test -p etalink-store --test s3_live
```

Last qualified: Garage 1.3.1, on 2026-10-09, all three live tests. Garage omits
`NextUploadIdMarker` when a truncated multipart page ends on the last upload of
its key; the adapter then continues after that upload.

Cloudflare R2 was qualified on 2026-10-01: private Standard bucket in APAC,
default jurisdiction, endpoint `https://<account-id>.r2.cloudflarestorage.com`,
region `auto`. All three live tests passed, including same-key multipart
pagination and abort with the listed identifiers. The multipart continuation
marker is provider-defined; it need not equal the last listed upload ID.
Source the `ETALINK_S3_*` key pair from a protected file inside the test
subprocess. Never paste credentials into arguments or print their environment.
R2 `init`, `storage check`, and a scratch filesystem-to-R2 migration also passed,
including unchanged private download bytes and public full/range responses.
This does not qualify other R2 jurisdictions or production deployment.

The Nix package records the flake revision (`self.rev`, or `self.dirtyRev`)
in `ETALINK_BUILD_REVISION`; `GET /v1/capabilities` reports it as
`build.revision`. A plain `cargo build` records none.

## 4. Dependencies

Workspace versions live in `[workspace.dependencies]` and are pinned exactly by
`Cargo.lock`. Both files are coordinator-owned after bootstrap; a task that needs
a new dependency must ask for approval and update dependent tests.

Implemented dependency set includes `axum`, `tokio`, `serde`, `serde_json`,
`thiserror`, `clap`, `async-trait`, `bytes`, `futures-core`/`futures-util`,
`getrandom`, `sha2`, `sqlx` with SQLite, `aws-sdk-s3`, `reqwest` without TLS,
`rustix` filesystem operations, `tracing`, and `tracing-subscriber`; for link
previews `etalink-server` also uses `ab_glyph` (glyph outlines), `png` (card
encoding and template decoding), and `sha2` (card cache keys and entity tags);
`tower` and
`tempfile` support tests. The `etalink-e2e` crate links no workspace crate and
uses no HTTP client: it speaks HTTP/1.1 over `std::net` to the binaries it starts. `getrandom` provides operating-system randomness for
identifiers and credentials. `sha2` supplies object digests and credential
hashing. The CLI's reqwest build intentionally has no TLS feature and ignores
ambient proxy settings because it refuses every endpoint except literal
loopback or tailnet HTTP.

`etalink-server` bundles the DejaVu Sans and DejaVu Sans Bold fonts under
`crates/etalink-server/assets/fonts/` and embeds them with `include_bytes!`, so
the card renderer needs no font from the host; an operator can configure other
font files (`title_font`, `description_font`), which are read once at startup.
The licence of the bundled fonts is the `LICENSE` file in that directory
(Bitstream Vera and public-domain DejaVu changes; keep it with the fonts). The fonts are not a Cargo dependency, so `deny` does not judge
them. The Nix source tree includes whole crate directories, so the fonts reach
the build.

Every added dependency must be a maintained release, reviewed for advisories,
licenses, native code, and build scripts. The `audit` and `deny` checks cover
advisories and licenses; native code and build scripts still need a reader.

The advisory database is pinned in `flake.lock`, so `audit` is reproducible and
knows nothing published after the pin. Refresh the pin before a release and
whenever dependencies change:

```sh
nix flake update advisory-db
```

To test against today's database without changing the lock:

```sh
nix build .#checks.x86_64-linux.audit --override-input advisory-db github:rustsec/advisory-db
```

A new licence fails `deny` until `deny.toml` allows it. Add the licence with
the crate that needs it; do not widen the list in advance.

Known warnings, accepted for now: `lru` 0.12.5 (RUSTSEC-2026-0002 and
RUSTSEC-2026-0253, unsound) comes from `aws-sdk-s3` 1.96.0. Newer SDK releases
use a fixed `lru` but require Rust 1.94.1, and the pinned toolchain is 1.94.0.
Update the SDK when the nixpkgs pin moves.

## 5. Layout

```text
flake.nix             crane package, checks, and pinned dev shell
crates/etalink-core  identifiers, DTOs, validation, limits, errors
crates/etalink-store bounded filesystem and S3-compatible storage adapters
crates/etalink-db    SQLite metadata, policy, lifecycle, quota, cleanup
crates/etalink-server private API, public viewer, and credential provisioning
crates/etalink-cli   private publish, inspect, download, and delete client; `etalink mcp` (src/mcp/)
crates/etalink-e2e   tests only: the real server and CLI binaries over loopback
docs/                 API contract, development, test strategy, coordination, reference design
```

## 6. Version control

Jujutsu (`jj`) manages this checkout. Workers do not push, do not move `main`, and
do not edit another task's workspace. Describe each change with `jj describe`
before handing it to the coordinator, including the commands run and their
results.
