#!/usr/bin/env bash
# Browser suite for the direct-v1 profile (docs/DIRECT_SITES.md).
#
#   nix develop .#browser --command tests/browser/direct.sh [chromium,firefox,webkit]
#
# The browser shell pins Playwright and its browsers. Nothing is fetched while
# the suite runs: every browser request goes to the local artifact server or
# to a local sentinel host. Results go to $DIRECT_RESULTS (default
# target/direct-results.json).
#
# Binaries: ETALINK_SERVER_BIN and ETALINK_BIN when both are set, otherwise a
# debug build in $CARGO_TARGET_DIR (default target/).
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
: "${PLAYWRIGHT_BROWSERS_PATH:?run inside nix develop .#browser}"
target=${CARGO_TARGET_DIR:-$root/target}
if [ -z "${ETALINK_SERVER_BIN:-}" ] || [ -z "${ETALINK_BIN:-}" ]; then
  cargo build --quiet --manifest-path "$root/Cargo.toml" -p etalink-server -p etalink-cli
  ETALINK_SERVER_BIN=$target/debug/etalink-server
  ETALINK_BIN=$target/debug/etalink
fi
out=${DIRECT_RESULTS:-$target/direct-results.json}
mkdir -p "$(dirname "$out")"
exec python3 -I "$root/tests/browser/direct.py" \
  --browsers "${1:-chromium,firefox,webkit}" \
  --output "$out" \
  --server-bin "$ETALINK_SERVER_BIN" \
  --cli-bin "$ETALINK_BIN"
