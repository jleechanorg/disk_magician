#!/usr/bin/env bash
# Upgrade a host from a prebuilt, independently verified release package.
# No local compilation with an old launcher, no PATH `diskm` bootstrap and no
# previous-generation executable invocation.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd -P)
usage() {
  printf '%s\n' 'Usage: scripts/deploy_native.sh --budget-bytes BYTES [--package DIR --manifest FILE --manifest-sha256 HEX] [--check]' >&2
}
budget= package= manifest= manifest_sha= check=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --budget-bytes) budget=${2:-}; shift 2 ;;
    --package) package=${2:-}; shift 2 ;;
    --manifest) manifest=${2:-}; shift 2 ;;
    --manifest-sha256) manifest_sha=${2:-}; shift 2 ;;
    --check) check=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage; exit 2 ;;
  esac
done
[[ ${budget:-} =~ ^[1-9][0-9]*$ ]] || { usage; exit 2; }
[ -n "$package" ] && [ -n "$manifest" ] && [ -n "$manifest_sha" ] || {
  echo 'verified independent release package and manifest are required; refusing local legacy bootstrap' >&2
  exit 75
}
args=(--package "$package" --manifest "$manifest" --manifest-sha256 "$manifest_sha")
[ "$check" = 1 ] && args+=(--check)
"$repo/scripts/install_independent.sh" "${args[@]}"
