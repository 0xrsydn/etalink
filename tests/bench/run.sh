#!/usr/bin/env bash
# Benchmark of publish time and public read latency (docs/BENCHMARKS.md).
#
#   nix develop .#bench --command tests/bench/run.sh [bench.py options]
#
# for example `--profile quick`, or `--compare tests/bench/baseline.json`.
# The bench shell pins the load generator (oha) and the static file server
# used as the comparison (Caddy). Everything runs on loopback against
# disposable local storage. Results go to $BENCH_RESULTS (default
# target/bench-results.json).
#
# Binaries: ETALINK_SERVER_BIN and ETALINK_BIN when both are set, otherwise
# a release build in $CARGO_TARGET_DIR (default target/). A debug build is
# several times slower and measures nothing useful.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
command -v oha >/dev/null || { echo "run inside nix develop .#bench" >&2; exit 2; }
command -v caddy >/dev/null || { echo "run inside nix develop .#bench" >&2; exit 2; }
target=${CARGO_TARGET_DIR:-$root/target}
if [ -z "${ETALINK_SERVER_BIN:-}" ] || [ -z "${ETALINK_BIN:-}" ]; then
  cargo build --quiet --release --manifest-path "$root/Cargo.toml" -p etalink-server -p etalink-cli
  ETALINK_SERVER_BIN=$target/release/etalink-server
  ETALINK_BIN=$target/release/etalink
fi
revision=$(cd "$root" && jj log -r @- --no-graph -T 'commit_id.short()' 2>/dev/null || true)
exec python3 -I "$root/tests/bench/bench.py" \
  --output "${BENCH_RESULTS:-$target/bench-results.json}" \
  --server-bin "$ETALINK_SERVER_BIN" \
  --cli-bin "$ETALINK_BIN" \
  --revision "$revision" \
  "$@"
