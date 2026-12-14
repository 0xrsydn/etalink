#!/usr/bin/env bash
# A bounded, read-only load test of a deployed server (docs/BENCHMARKS.md).
#
#   nix develop .#bench --command tests/bench/remote.sh [--rates 2,5,10,20] [--max-rate 50]
#
# Uses the `etalink` CLI on PATH (or $ETALINK_BIN) with its own configured
# endpoint and credential: it publishes one temporary 50-file artifact, sends
# GET requests for its files at a few fixed rates, and deletes it. Run it only
# against a server you operate. Results go to $BENCH_RESULTS (default
# target/bench-remote-results.json).
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
command -v oha >/dev/null || { echo "run inside nix develop .#bench" >&2; exit 2; }
cli=${ETALINK_BIN:-$(command -v etalink || command -v artifact)} || { echo "no etalink CLI on PATH" >&2; exit 2; }
exec python3 -I "$root/tests/bench/bench.py" --remote \
  --output "${BENCH_RESULTS:-${CARGO_TARGET_DIR:-$root/target}/bench-remote-results.json}" \
  --cli-bin "$cli" \
  "$@"
