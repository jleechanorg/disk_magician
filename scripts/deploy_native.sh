#!/usr/bin/env bash
# Build and install a standalone Disk Magician release from this checkout.
# Live host cutover requires verified deployment authority; this script never
# invokes or pins a previous-generation executable.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd -P)
if [[ ${1:-} != --budget-bytes || ! ${2:-} =~ ^[1-9][0-9]*$ || $# -gt 3 || ( $# == 3 && ${3:-} != --check ) ]]; then
  echo 'usage: scripts/deploy_native.sh --budget-bytes BYTES [--check]' >&2
  exit 2
fi
if [[ ${DISKM_DEPLOY_INNER:-0} != 1 ]]; then
  export DISKM_DEPLOY_INNER=1
  exec diskm run --repo "$repo" --purpose deploy-native-build --kind build --budget-bytes "$2" -- "$repo/scripts/deploy_native.sh" "$@"
fi
[[ ${DISKM_MANAGED_RUN:-} == 1 ]]
: "${OUTPUT_ROOT:?managed build requires OUTPUT_ROOT}"
cd "$repo"
export CARGO_TARGET_DIR="${OUTPUT_ROOT}/target"
metadata="${DISK_MAGICIAN_STATE_DIR:-$HOME/.disk_magician_state}/deployed.json"
native="$HOME/.local/libexec/diskm-native"
sha=$(git rev-parse HEAD)
platform=$(uname -s)
cargo build --locked --release --manifest-path rust/Cargo.toml
candidate="$CARGO_TARGET_DIR/release/diskm"
if [[ $platform == Darwin ]]; then
  identity=${DISKM_CODESIGN_IDENTITY:-Apple Development}
  [[ $identity != - ]]
  codesign --force --timestamp=none --sign "$identity" --identifier com.jleechanorg.disk-magician "$candidate"
  codesign --verify --strict "$candidate"
  requirement() { codesign -d -r- "$1" 2>&1 | sed -n 's/^designated => //p'; }
  if [[ -f "$HOME/.local/bin/diskm" && ! -L "$HOME/.local/bin/diskm" ]]; then
    old=$(requirement "$HOME/.local/bin/diskm")
    [[ -n $old && $(requirement "$candidate") == "$old" ]]
  fi
fi
"$candidate" inventory rust/src >/dev/null
"$candidate" review >/dev/null
"$candidate" capabilities >/dev/null
"$candidate" time-windows >/dev/null
"$candidate" volume verify-mount "$("$candidate" volume path scratch)" || true
digest=$(shasum -a 256 "$candidate" | awk '{print $1}')
printf 'candidate=%s sha256=%s platform=%s\n' "$sha" "$digest" "$platform"
[[ ${3:-} != --check ]] || exit 0
git diff-index --quiet HEAD --
if [[ "$platform" != Linux ]]; then
  echo "refusing live cutover on $platform: independent install proof is not complete" >&2
  exit 75
fi
release="$native/$sha/diskm"
if [[ ! -f "$release" ]]; then
  mkdir -p "$(dirname "$release")"
  install -m 0755 "$candidate" "$release.tmp.$$"
  mv "$release.tmp.$$" "$release"
fi
alias_dir="$HOME/.local/bin"
mkdir -p "$alias_dir" "$(dirname "$metadata")"
for alias in diskm disk-magician; do
  ln -sfn "$release" "$alias_dir/$alias"
done
python3 - "$metadata" "$sha" "$digest" "$release" <<'PY'
import datetime, json, pathlib, sys
metadata, sha, digest, path = sys.argv[1:]
value = {}
try:
    value = json.loads(pathlib.Path(metadata).read_text())
    if not isinstance(value, dict):
        value = {}
except (OSError, ValueError):
    pass
value.update({
    "binary_path": path,
    "binary_sha256": digest,
    "deployed_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
    "installed_version": "0.3.0",
    "source_sha": sha,
})
pathlib.Path(metadata).write_text(json.dumps(value, sort_keys=True) + "\n")
PY
printf 'deployed revision=%s binary_sha256=%s platform=%s\n' "$sha" "$digest" "$platform"
