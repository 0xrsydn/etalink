# Contributing to Etalink

Thank you for your interest in contributing to Etalink.

## Development Environment

The pinned toolchain is provided by Nix (`nix develop`):

```bash
nix develop --command cargo build --workspace
nix develop --command cargo fmt --all -- --check
nix develop --command cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" nix develop --command cargo doc --workspace --no-deps --document-private-items
nix develop --command cargo test --workspace
nix flake check
```

Without Nix, use Rust 1.94.0 or later with `cargo` and `sqlite3`. See
[`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md) for details on the browser,
compatibility, and benchmark suites.

## Expectations

- **Contract & docs:** Read [`docs/API_CONTRACT.md`](docs/API_CONTRACT.md)
  before changing behavior. Update `docs/API_CONTRACT.md`,
  `docs/CONFIGURATION.md`, and `docs/TEST_STRATEGY.md` in the same PR when
  changing documented behavior.
- **Security & fail-closed design:**
  - Application `unsafe` code is forbidden workspace-wide.
  - Never normalize untrusted paths into permitted ones; reject invalid input
    explicitly.
  - Never log bearer credentials, publication capability IDs, or private
    content.
  - Add negative tests for every validation or authorization change.
- **Dependencies:** New dependencies must be from crates.io, pass `cargo deny`
  and `cargo audit`, and have minimal native/build-script surface.
- **Compatibility:** Changes to the wire format, manifest, or data directory
  layout must pass `tests/compat/run.sh`.
