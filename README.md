<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="assets/banner-light.png">
    <img src="assets/banner-light.png" alt="Etalink — Self-hostable artifact sharing for humans and AI agents" width="100%">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/0xrsydn/etalink/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/0xrsydn/etalink/ci.yml?branch=main&style=flat-square&label=ci" alt="CI"></a>
  <a href="https://github.com/0xrsydn/etalink/tags"><img src="https://img.shields.io/github/v/tag/0xrsydn/etalink?style=flat-square&label=version&color=1D4ED8" alt="Version"></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-1.94%2B-0F1E3A?style=flat-square&logo=rust&logoColor=white" alt="Rust 1.94+"></a>
  <a href="flake.nix"><img src="https://img.shields.io/badge/nix-flake-1E3A5F?style=flat-square&logo=nixos&logoColor=white" alt="Nix Flake"></a>
  <a href="docs/MCP.md"><img src="https://img.shields.io/badge/mcp-stdio-1D4ED8?style=flat-square" alt="MCP stdio"></a>
  <a href="docs/DEPLOYMENT.md"><img src="https://img.shields.io/badge/cli-linux%20%7C%20macos-0F1E3A?style=flat-square" alt="CLI Linux and macOS"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-1E3A5F?style=flat-square" alt="MIT License"></a>
</p>

<p align="center">
  <strong>Own your artifacts — no vendor lock-in to platform-bound AI publishers.</strong><br>
  Publish finished HTML reports, interactive WASM/JS apps, datasets, charts, and media from your terminal or AI coding agent to read-only links on your own domain.
</p>

<p align="center">
  <a href="#install">Install</a> &middot;
  <a href="#quickstart">Quickstart</a> &middot;
  <a href="#why-etalink">Why Etalink</a> &middot;
  <a href="#cli-and-agent-usage">CLI &amp; Agents</a> &middot;
  <a href="#self-hosting">Self-Hosting</a> &middot;
  <a href="#security-model">Security</a> &middot;
  <a href="#documentation">Docs</a>
</p>

---

```bash
etalink publish ./report.html --kind web --title "Q3 report" --public
# https://share.example.com/p/q3-report-pub_...
```

## Why Etalink

AI coding agents and scripts produce finished files — interactive dashboards, static web apps, WASM demos, Parquet datasets, rendered videos — that you want to share with a single link without handing them to a proprietary platform.

| Capability | What Etalink provides |
| --- | --- |
| **Static files only** | Accepts finished files and bundles; never executes uploads, runs user-supplied builds, or transcodes media on the server. |
| **Sandboxed by default** | Public pages run under a strict `Content-Security-Policy` sandbox (`sandbox allow-scripts allow-downloads`, no `allow-same-origin`). |
| **Direct isolated origins** | Optional `--mode direct` serves web bundles on per-artifact origins (`https://<id>.sites.example.com/`) with COOP/COEP for browser storage, workers, and multi-threaded `SharedArrayBuffer` / WASM ([`docs/DIRECT_SITES.md`](docs/DIRECT_SITES.md)). |
| **Agent-native workflow** | Scriptable CLI (`--json`, stable exit codes), built-in `etalink setup` skill installer for coding agents, and an `etalink mcp` stdio server ([`docs/MCP.md`](docs/MCP.md)). |
| **Single binary, flexible storage** | One Rust server binary + SQLite metadata, storing objects on local disk or any S3-compatible bucket (Garage, MinIO, AWS S3, Cloudflare R2). |
| **Media, range reads & previews** | HTTP `206` byte-range streaming (MP4, PMTiles, ONNX/GGUF weights, Parquet), DuckDB-WASM data viewer ([`docs/DATA_VIEWER.md`](docs/DATA_VIEWER.md)), Open Graph link-preview cards, and optional view counts. |

## Architecture

```mermaid
flowchart LR
  Agent["CLI / AI Agent<br/>(etalink / etalink mcp)"] -->|Bearer token over loopback or tailnet| Private["etalink-server<br/>Private API"]
  Private --> DB[(SQLite metadata)]
  Private --> Store[(Disk / S3 / R2 / Garage)]
  Public["etalink-server<br/>Public Viewer"] --> DB
  Public --> Store
  TLS["Reverse Proxy / TLS<br/>(Caddy / Cloudflare)"] --> Public
  Browser["Viewer Browser"] -->|Sandboxed /p/... or Direct Origin| TLS
```

## Install

### Shell installer (Linux, macOS, NixOS)

Installs verified release binaries (SHA-256 checked against `SHA256SUMS`) to `~/.local/bin` without `sudo`. Automatically detects OS/architecture (including macOS Rosetta 2) and routes to `nix profile install` on NixOS:

```bash
curl -fsSL https://raw.githubusercontent.com/0xrsydn/etalink/main/install.sh | sh
```

Common options (`--dry-run` previews without changing anything):

```bash
# Preview the resolved target and URL first
curl -fsSL https://raw.githubusercontent.com/0xrsydn/etalink/main/install.sh | sh -s -- --dry-run

# Pin a specific release, or install only the CLI (`etalink`)
curl -fsSL https://raw.githubusercontent.com/0xrsydn/etalink/main/install.sh | sh -s -- --version v0.0.1 --component cli
```

### Other install methods

| Platform / Tool | Command |
| --- | --- |
| **Nix** | `nix profile install github:0xrsydn/etalink` *(declarative NixOS server: [`docs/NIXOS.md`](docs/NIXOS.md))* |
| **Cargo (Rust 1.94+)** | `cargo install --locked --git https://github.com/0xrsydn/etalink etalink-cli` *(add `etalink-server` on Linux)* |
| **Docker** | `docker compose -f deploy/docker/compose.yml up -d` *(see [`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md))* |

*(macOS builds the `etalink` CLI and `etalink mcp` natively; `etalink-server` runs on Linux or in Docker.)*

## Quickstart

Run the server and publish your first bundle locally in under a minute:

```bash
# Build with Nix (or use `cargo build --release` with Rust 1.94+)
nix build

DATA=$(mktemp -d)
result/bin/etalink-server provision --data-dir "$DATA" --namespace owner \
  --scope upload --scope read_private --scope delete --scope publish_public \
  --secret-file "$DATA/token"

result/bin/etalink-server --data-dir "$DATA" \
  --bind 127.0.0.1:8787 \
  --public-bind 127.0.0.1:8788 \
  --public-base-url http://127.0.0.1:8788 &

ETALINK_TOKEN=$(cat "$DATA/token") result/bin/etalink \
  --endpoint http://127.0.0.1:8787 \
  publish ./some-site --directory --public
```

Open the printed URL in your browser. To run in a container instead, see [`Dockerfile`](Dockerfile) and [`deploy/docker/compose.yml`](deploy/docker/compose.yml).

## CLI and Agent Usage

```bash
export ETALINK_ENDPOINT=http://100.x.y.z:8787   # server loopback or tailnet address
export ETALINK_TOKEN=...                        # or pass --token-file

# Publish single files, directory sites, direct-origin WASM apps, or media
etalink publish ./report.html --kind web --title "Q3 Report" --public
etalink publish ./site --directory --public
etalink publish ./wasm-app --directory --mode direct --public
etalink publish ./demo.mp4 --kind media --title "Demo" --public

# Lifecycle management
etalink publish ./site --directory --update art_...       # new version, same URL
etalink publish ./site --directory --temporary 7d         # public for 7 days, then deleted
etalink publish ./site --directory --trial 1h             # separate temporary preview copy
etalink check ./site --directory --server                 # dry-run against server limits
etalink list --kind web --title report --public
etalink make-private art_...                              # revoke link on next request
etalink delete art_A art_B
```

### AI Coding Agents & MCP

Install the bundled agent skill without modifying agent settings (nothing is overwritten without `--force`):

```bash
etalink setup antigravity claude codex  # ~/.gemini/config/skills, ~/.claude/skills, ~/.agents/skills
etalink setup agy --dry-run             # preview what would be written
etalink setup --print                   # print the skill to stdout for any other agent
```

Or connect any MCP client over stdio (`etalink mcp` stays read-only / private-only unless explicit `--allow` flags are passed; see [`docs/MCP.md`](docs/MCP.md)):

```json
{
  "mcpServers": {
    "etalink": {
      "command": "etalink",
      "args": ["mcp", "--root", "/path/to/workspace", "--allow", "upload"]
    }
  }
}
```

## Self-Hosting

| Method | What is included | Guide |
| --- | --- | --- |
| **Docker** | Hardened multi-stage [`Dockerfile`](Dockerfile) (non-root UID `10001`, read-only rootfs) + [`deploy/docker/compose.yml`](deploy/docker/compose.yml) | [`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md) |
| **NixOS** | `nixosModules.etalink` with declared credentials, cleanup timer, and optional Caddy integration | [`docs/NIXOS.md`](docs/NIXOS.md) |
| **Linux systemd** | Systemd units + reverse-proxy recipes for Caddy, Cloudflare Tunnel, tailnet-only setups, and auth gates | [`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md) |
| **CLI (Linux & macOS)** | `etalink` and `etalink mcp` build natively on Linux and macOS (`cargo build --release -p etalink-cli`) | [`docs/CONFIGURATION.md`](docs/CONFIGURATION.md) |

One TOML file configures storage, limits, link-preview cards, view counts, and site domains. `etalink-server init` writes a starter file and `etalink-server storage check` validates it.

## Security Model

- **Public links are bearer capabilities** meant for non-sensitive content: anyone with the URL can read it, and downloaded copies cannot be recalled.
- **Unfinished uploads stay private** and unreadable; private routes authorize before disclosing data or metadata; paths, manifests, and media types are treated as untrusted.
- **Status:** Early release (`v0.0.1`), running in production for its author. Automated tests, Hegel property checks, and reviews are not a formal security audit.
- **Not implemented:** per-viewer share grants and browser login sessions (see [`docs/API_CONTRACT.md`](docs/API_CONTRACT.md) and [`SECURITY.md`](SECURITY.md)).

## Development and Testing

```bash
nix develop --command cargo build --workspace
nix develop --command cargo clippy --workspace --all-targets -- -D warnings
nix develop --command cargo test --workspace
nix flake check                                         # fmt, deny, audit, clippy, docs, unit/props/e2e tests, NixOS VM test
nix develop .#browser --command tests/browser/run.sh    # Playwright headless-browser suite
```

## Repository Layout

| Path | Purpose |
| --- | --- |
| `crates/etalink-core` | Identifiers, DTOs, validation, limits, media inspection, errors |
| `crates/etalink-store` | Bounded filesystem and S3-compatible storage adapters |
| `crates/etalink-db` | SQLite metadata, policy, lifecycle, quota, and two-phase cleanup |
| `crates/etalink-server` | Private upload API, public viewer, Open Graph cards, credential provisioning |
| `crates/etalink-cli` | `etalink` client CLI and `etalink mcp` stdio server |
| `crates/etalink-e2e` | End-to-end tests driving real server and CLI binaries over loopback |
| `crates/etalink-props` | Hegel property-based and stateful concurrency model tests |
| `nix/` | NixOS module and QEMU/KVM integration test |
| `deploy/` | Docker Compose, systemd units, Cloudflare Tunnel, and R2 helpers |
| `tests/` | Playwright browser suites, compatibility harness, and benchmarks |

## Documentation

- [API Contract](docs/API_CONTRACT.md) — exact wire protocol, CLI/server guarantees, and [public viewer](docs/API_CONTRACT.md#11-public-viewer)
- [Configuration](docs/CONFIGURATION.md) · [Deployment](docs/DEPLOYMENT.md) · [NixOS Module](docs/NIXOS.md)
- [MCP Adapter](docs/MCP.md) · [Direct Sites](docs/DIRECT_SITES.md) · [Data Viewer](docs/DATA_VIEWER.md)
- [Development](docs/DEVELOPMENT.md) · [Test Strategy](docs/TEST_STRATEGY.md) · [Benchmarks](docs/BENCHMARKS.md)
- [Reference System Design](docs/reference-design/SYSTEM_DESIGN.md) · [Security Requirements](docs/reference-design/SECURITY.md)
- [Security Policy](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [Agent Instructions](AGENTS.md)

## License

MIT ([`LICENSE`](LICENSE)). Bundled DejaVu Sans fonts keep their Bitstream Vera / DejaVu license in [`crates/etalink-server/assets/fonts/LICENSE`](crates/etalink-server/assets/fonts/LICENSE).

<sub>Etalink was named "artifact sharing" until 2026-11-15. Former command names, environment variables, and configuration paths remain supported; see "Names from before the rename" in <a href="docs/CONFIGURATION.md">docs/CONFIGURATION.md</a>.</sub>
