#!/usr/bin/env bash
# Old/new client-server combinations for the data-viewer profile.
#
#   nix develop .#browser --command tests/compat/run.sh
#
# The browser shell is the default shell plus Python (and the browser tools,
# which this suite does not use).
#
# The old side is the baseline: the last revision before presentation profiles
# and capability reports, named in tests/compat/BASELINE. The script builds it
# with Nix from this repository's history. Set OLD_PACKAGE to a finished build
# of that revision to skip the build (bin/artifact-server and bin/artifact).
# The suite stops before any check when the old build is not older than
# capability reports, because every check would then compare new with new.
#
# This build's binaries come from NEW_BIN when set, otherwise a debug build in
# $CARGO_TARGET_DIR (default target/). Results go to $COMPAT_RESULTS (default
# target/compat-results.json).
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
if [ -z "${OLD_PACKAGE:-}" ]; then
  baseline=$(tr -d '[:space:]' < "$root/tests/compat/BASELINE")
  # A jj side workspace has no .git directory; ask git where the repository is.
  repository=$(git -C "$root" rev-parse --path-format=absolute --git-common-dir 2>/dev/null) || {
    echo "no git repository at $root: set OLD_PACKAGE to a build of revision $baseline" >&2
    exit 1
  }
  echo "building the baseline, revision $baseline" >&2
  OLD_PACKAGE=$(nix build --no-link --print-out-paths "git+file://${repository%/.git}?rev=$baseline#default")
fi
target=${CARGO_TARGET_DIR:-$root/target}
if [ -z "${NEW_BIN:-}" ]; then
  cargo build --quiet --manifest-path "$root/Cargo.toml" -p etalink-server -p etalink-cli
  NEW_BIN=$target/debug
fi
out=${COMPAT_RESULTS:-$target/compat-results.json}
mkdir -p "$(dirname "$out")"
command -v python3 >/dev/null || { echo "python3 is missing: run inside nix develop .#browser" >&2; exit 1; }
exec python3 -I "$root/tests/compat/compat.py" --old "$OLD_PACKAGE/bin" --new "$NEW_BIN" --output "$out"
