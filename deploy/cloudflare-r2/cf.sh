#!/usr/bin/env bash
# Provision the Etalink R2 bucket with Cloudflare's `cf` CLI.
#
#   ./cf.sh plan  [--config FILE]              read-only: show what apply would change
#   ./cf.sh apply [--config FILE] [CF_ARGS...] create the bucket and set its rules
#
# CF_ARGS are passed to every command that changes something, for example
# `--dry-run`, or `--guard-approve` for a guarded `cf` wrapper.
#
# The desired state lives in bucket.json and is shared with alchemy.run.ts, so
# both paths create the same bucket. Requires `cf` (authenticated) and `jq`.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
config="$here/bucket.json"
mode="${1:-}"
shift || true
if [[ "${1:-}" == "--config" ]]; then
  config="$2"
  shift 2
fi
cf_args=("$@")

case "$mode" in
  plan | apply) ;;
  *)
    echo "usage: $0 plan|apply [--config FILE] [CF_ARGS...]" >&2
    exit 2
    ;;
esac

name="$(jq -er '.name' "$config")"
location="$(jq -er '.locationHint' "$config")"
storage_class="$(jq -er '.storageClass // "Standard"' "$config")"
public_access="$(jq -r '.publicAccess // false' "$config")"
abort_days="$(jq -er '.abortIncompleteMultipartUploadsAfterDays' "$config")"

if [[ "$public_access" != "false" ]]; then
  # Etalink serves every file through its own viewer; a public bucket
  # would bypass withdrawal, deletion, and the sandbox headers.
  echo "refusing: publicAccess must be false for Etalink buckets" >&2
  exit 2
fi

desired_rules="$(jq -cn --argjson days "$abort_days" '[{
  id: "abort-stale-multipart",
  enabled: true,
  conditions: { prefix: "" },
  abortMultipartUploadsTransition: {
    condition: { type: "Age", maxAge: ($days * 86400) }
  }
}]')"

changes=0
exists=false
if cf r2 buckets list 2>/dev/null | jq -e --arg n "$name" '.buckets[]? | select(.name == $n)' >/dev/null; then
  exists=true
fi

if [[ "$exists" == "true" ]]; then
  echo "bucket $name: exists"
else
  echo "bucket $name: create (location $location, storage class $storage_class)"
  changes=$((changes + 1))
  if [[ "$mode" == "apply" ]]; then
    cf r2 buckets create --name "$name" --location-hint "$location" \
      --storage-class "$storage_class" "${cf_args[@]}"
  fi
fi

current_rules='[]'
if [[ "$exists" == "true" ]]; then
  current_rules="$(cf r2 buckets lifecycle get "$name" 2>/dev/null | jq -c '.rules // []' || echo '[]')"
fi
normalize='[.[] | {id, abort: .abortMultipartUploadsTransition.condition.maxAge}] | sort_by(.id)'
if [[ "$(jq -c "$normalize" <<<"$current_rules")" == "$(jq -c "$normalize" <<<"$desired_rules")" ]]; then
  echo "lifecycle: up to date (abort incomplete multipart uploads after $abort_days days)"
else
  echo "lifecycle: set (abort incomplete multipart uploads after $abort_days days)"
  changes=$((changes + 1))
  if [[ "$mode" == "apply" ]]; then
    cf r2 buckets lifecycle update "$name" --rules "$desired_rules" --force "${cf_args[@]}"
  fi
fi

if [[ "$mode" == "plan" ]]; then
  echo "plan: $changes change(s)"
fi
