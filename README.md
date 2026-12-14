# Etalink

Publish finished files — an HTML report, a built site, a chart, a dataset —
from the command line or an agent, and share them through read-only links on
your own domain.

```bash
etalink publish ./report.html --kind web --title "Q3 report" --public
# https://share.example.com/p/q3-report-pub_…/
```

- A private upload API, reached over loopback or a Tailscale address with a
  bearer secret, and a CLI (`etalink`) and MCP adapter (`etalink mcp`) that
  talk to it.
- A public viewer behind your TLS front. Pages run under a sandboxing content
  security policy by default; uploads are never executed on the server.
- One Rust binary per side, SQLite metadata, and files on local disk or in an
  S3-compatible bucket (Garage, MinIO, AWS S3, Cloudflare R2).

Public links are for non-sensitive content: anyone with the URL can read it,
and a downloaded copy cannot be recalled. Status: prototype, running in
production for its author. The security design is a set of requirements, not
an audit.

## Try it locally

```bash
nix build                      # result/bin/etalink-server and result/bin/etalink
DATA=$(mktemp -d)
result/bin/etalink-server provision --data-dir "$DATA" --namespace owner \
  --scope upload --scope read_private --scope delete --scope publish_public \
  --secret-file "$DATA/token"
result/bin/etalink-server --data-dir "$DATA" --bind 127.0.0.1:8787 \
  --public-bind 127.0.0.1:8788 --public-base-url http://127.0.0.1:8788 &
ETALINK_TOKEN=$(cat "$DATA/token") result/bin/etalink \
  --endpoint http://127.0.0.1:8787 publish ./some-site --directory --public
```

Open the printed URL. Without Nix, `cargo build --release` builds the same
binaries (Rust 1.94 or later).

## Run your own

- **Docker:** multi-stage `Dockerfile` and Compose template in
  [`deploy/docker/compose.yml`](deploy/docker/compose.yml).
- **NixOS:** `nixosModules.etalink` runs the server with declared credentials,
  the cleanup timer, and optionally Caddy. See [`docs/NIXOS.md`](docs/NIXOS.md).
- **Any Linux host:** systemd units, and recipes for Caddy, Cloudflare Tunnel,
  a tailnet-only instance, and login gates, in
  [`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md).
- **CLI on Linux & macOS:** `etalink` and `etalink mcp` build natively on both
  Linux and macOS (`cargo build --release -p etalink-cli`).
- **Configuration:** one TOML file — storage, limits, link-preview cards,
  view counts, site domains — in [`docs/CONFIGURATION.md`](docs/CONFIGURATION.md).
  `etalink-server init` writes one, and `etalink-server storage check`
  validates it.

## Use it

```bash
export ETALINK_ENDPOINT=http://100.x.y.z:8787   # the server's tailnet address
export ETALINK_TOKEN=...                        # or --token-file
etalink publish ./report.html --kind web --title "Report" --public
etalink publish ./site --directory --public     # index.html → web bundle
etalink publish ./site --directory --update art_…  # new version, same URL
etalink publish ./site --directory --temporary 7d  # public for 7 days, then deleted
etalink check ./site --directory --server       # what the server would accept
etalink list --kind web --title chart --public
etalink make-private art_…
etalink delete art_A art_B
```

To teach a coding agent to publish with the CLI, install the Etalink skill
for it. Nothing is overwritten without `--force`, and no agent setting changes:

```bash
etalink setup antigravity claude codex  # ~/.gemini/config/skills, ~/.claude/skills, ~/.agents/skills (Codex and pi)
etalink setup agy --dry-run             # alias for antigravity; show what would be written
etalink setup --print                   # the skill on stdout, for any other agent
```

Every command takes `--json` and exits with a stable code, so scripts and
agents can drive it. `etalink mcp` exposes the same commands as Model Context
Protocol tools over stdio ([`docs/MCP.md`](docs/MCP.md)).

## Features

- **Links:** a public link always serves the newest version;
  `make-public --version` pins one; `--expires-in` ends a link at a set time;
  `make-private` or `delete` ends it on the next request.
- **Scheduled deletion:** `--delete-after 30d`, or `--temporary 7d` to share
  and then delete.
- **Trial copies:** `--trial 1h` publishes the same input as a separate
  temporary artifact to review before it goes live.
- **Link previews** (`[public.link_preview]`): Open Graph tags and a generated
  card, with your template, fonts, colors, and site name; `--description` and
  `--preview-image` per artifact.
- **Direct sites** (`--mode direct`, with a site domain): a web bundle served
  from an origin of its own, with browser storage, workers, and
  `SharedArrayBuffer` ([`docs/DIRECT_SITES.md`](docs/DIRECT_SITES.md)).
- **Data viewer** (`data-viewer-v1`): Parquet files queried in the viewer's
  browser with DuckDB-WASM ([`docs/DATA_VIEWER.md`](docs/DATA_VIEWER.md)).
- **Range reads** from pages, for PMTiles, model weights, and other large
  files.
- **View counts** (`[public.view_counts]`), optionally forwarded to Umami.

What is supported, and what is refused explicitly, is defined in
[`docs/API_CONTRACT.md`](docs/API_CONTRACT.md). Not implemented: share grants
and per-viewer links, and browser sessions.

## Build and test

```bash
nix develop --command cargo build --workspace
nix develop --command cargo clippy --workspace --all-targets -- -D warnings
nix develop --command cargo test --workspace
nix flake check      # package, lints, docs, audit, licences, tests, e2e, and the NixOS VM test
nix develop .#browser --command tests/browser/run.sh   # headless-browser suites (separate)
```

[`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md) covers the pinned toolchain and
every check; [`docs/TEST_STRATEGY.md`](docs/TEST_STRATEGY.md) what each suite
covers.

## Layout

```text
crates/etalink-core    identifiers, DTOs, validation, limits, errors
crates/etalink-store   bounded filesystem and S3-compatible storage adapters
crates/etalink-db      SQLite metadata, policy, lifecycle, quota, cleanup
crates/etalink-server  private API, public viewer, and credential provisioning
crates/etalink-cli     the etalink client and its MCP adapter
crates/etalink-e2e     tests only: the real server and CLI binaries over loopback
crates/etalink-props   tests only: Hegel property-based and stateful model tests
nix/                   the NixOS module and its VM test
tests/browser          Playwright suites (nix develop .#browser)
tests/compat           old/new client-server combinations against an earlier build
deploy/docker          Docker Compose template for containerized deployment
deploy/cloudflare-r2   R2 bucket helper (cf CLI or Alchemy)
docs/                  contract, configuration, deployment, development
```

## Documentation

- [API contract](docs/API_CONTRACT.md): what is implemented, including the
  [public viewer](docs/API_CONTRACT.md#11-public-viewer)
- [Configuration](docs/CONFIGURATION.md), [deployment](docs/DEPLOYMENT.md),
  [NixOS module](docs/NIXOS.md)
- [Development](docs/DEVELOPMENT.md), [test strategy](docs/TEST_STRATEGY.md),
  [benchmarks](docs/BENCHMARKS.md)
- [Reference system design](docs/reference-design/SYSTEM_DESIGN.md) and
  [security requirements](docs/reference-design/SECURITY.md) (include future
  requirements; the contract defines what exists)
- [Security policy](SECURITY.md), [contributing guide](CONTRIBUTING.md), and
  [agent instructions](AGENTS.md)

## License

MIT ([`LICENSE`](LICENSE)). Bundled DejaVu Sans fonts keep their Bitstream Vera
/ DejaVu license in
[`crates/etalink-server/assets/fonts/LICENSE`](crates/etalink-server/assets/fonts/LICENSE).

Etalink was called "artifact sharing" until 2026-11-15. The former command
names, environment variables, and configuration locations still work; see
"Names from before the rename" in [`docs/CONFIGURATION.md`](docs/CONFIGURATION.md).
