#!/usr/bin/env bash
# Browser suite for the data-viewer-v1 profile (docs/DATA_VIEWER.md).
#
#   nix develop .#browser --command tests/browser/run.sh [chromium,firefox,webkit]
#
# The browser shell pins Playwright and its browsers, the DuckDB CLI that writes
# the synthetic Parquet fixtures, and the DuckDB-WASM runtime (fetched by Nix
# with the npm registry's SRI digests). Nothing is fetched while the suite runs:
# every browser request goes to the local artifact server through a recording
# proxy. Results go to $BROWSER_RESULTS (default target/browser-results.json).
#
# Binaries: ETALINK_SERVER_BIN and ETALINK_BIN when both are set, otherwise a
# debug build in $CARGO_TARGET_DIR (default target/).
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
: "${DATA_VIEWER_RUNTIME:?run inside nix develop .#browser}"
: "${PLAYWRIGHT_BROWSERS_PATH:?run inside nix develop .#browser}"
target=${CARGO_TARGET_DIR:-$root/target}
if [ -z "${ETALINK_SERVER_BIN:-}" ] || [ -z "${ETALINK_BIN:-}" ]; then
  cargo build --quiet --manifest-path "$root/Cargo.toml" -p etalink-server -p etalink-cli
  ETALINK_SERVER_BIN=$target/debug/etalink-server
  ETALINK_BIN=$target/debug/etalink
fi
out=${BROWSER_RESULTS:-$target/browser-results.json}
mkdir -p "$(dirname "$out")"
exec python3 -I "$root/tests/browser/suite.py" \
  --browsers "${1:-chromium,firefox,webkit}" \
  --output "$out" \
  --server-bin "$ETALINK_SERVER_BIN" \
  --cli-bin "$ETALINK_BIN"
