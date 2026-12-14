#!/usr/bin/env bash
# Live agent test of Etalink through MCP and the CLI (docs/MCP.md section 7).
#
#   tests/agent/run.sh [--surface mcp|cli]... [--scenario NAME]... [--runs 3]
#                      [--model deepseek/deepseek-flash] [--strict] [--keep]
#
# A real coding agent (pi, from PATH or $PI_BIN) and a real model use Etalink
# against disposable loopback servers with synthetic credentials, inside a
# bubblewrap sandbox (bwrap from PATH or $BWRAP). It calls the model provider,
# so it costs money and needs the provider key of --model in the environment
# (DEEPSEEK_API_KEY by default); no other variable reaches the sandbox. It
# never runs in `nix flake check`. The binaries come from $ETALINK_BIN and
# $ETALINK_SERVER_BIN, or are built into the cargo target directory. Results
# go to $AGENT_RESULTS (default target/agent/<UTC time>.json), with each run's
# pi transcript beside it.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
pi=${PI_BIN:-$(command -v pi)} || { echo "no pi on PATH; set PI_BIN" >&2; exit 2; }
bwrap=${BWRAP:-$(command -v bwrap)} || { echo "no bwrap on PATH; set BWRAP" >&2; exit 2; }
target=${CARGO_TARGET_DIR:-$root/target}
if [[ -z ${ETALINK_BIN:-} || -z ${ETALINK_SERVER_BIN:-} ]]; then
  (cd "$root" && cargo build --quiet -p etalink-cli -p etalink-server)
fi
cli=${ETALINK_BIN:-$target/debug/etalink}
server=${ETALINK_SERVER_BIN:-$target/debug/etalink-server}
out=${AGENT_RESULTS:-$target/agent/$(date -u +%Y%m%dT%H%M%SZ).json}
exec python3 -I "$root/tests/agent/agent.py" --cli-bin "$cli" --server-bin "$server" \
  --pi-bin "$pi" --bwrap "$bwrap" --repo "$root" --output "$out" "$@"
