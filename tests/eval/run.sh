#!/usr/bin/env bash
# Metrics eval of a deployed server (docs/EVAL.md).
#
#   tests/eval/run.sh [--browser chromium] [--compare earlier.json]
#   nix develop .#browser --command tests/eval/run.sh --browser chromium
#
# Uses the `etalink` CLI on PATH (or $ETALINK_BIN) with its own configured
# endpoint and credential. It publishes three temporary public artifacts,
# measures them through their public URLs, and deletes them. Run it only
# against a server you operate. Results go to $EVAL_RESULTS (default
# target/eval/<UTC time>.json).
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
cli=${ETALINK_BIN:-$(command -v etalink || command -v artifact)} || { echo "no etalink CLI on PATH" >&2; exit 2; }
command -v curl >/dev/null || { echo "curl is required" >&2; exit 2; }
out=${EVAL_RESULTS:-${CARGO_TARGET_DIR:-$root/target}/eval/$(date -u +%Y%m%dT%H%M%SZ).json}
exec python3 -I "$root/tests/eval/eval.py" --cli-bin "$cli" --output "$out" "$@"
