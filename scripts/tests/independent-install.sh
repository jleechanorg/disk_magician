#!/usr/bin/env bash
# Clean-host installer proof. Isolation: fixture HOME/package; no real aliases.
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd -P)
work=$(mktemp -d "${OUTPUT_ROOT:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}}/diskm-install.XXXXXX")
trap 'rm -rf "${work:?}"' EXIT
package="$work/package" home="$work/home" state="$work/home/.disk_magician_state" bin="$work/home/.local/bin"
mkdir -p "$package" "$home" "$state" "$bin" "$work/legacy"
binary="$package/diskm"
if [ -n "${DISKM_TEST_PACKAGE_BINARY:-}" ]; then
  cp "$DISKM_TEST_PACKAGE_BINARY" "$binary"
elif [ -f "${CARGO_TARGET_DIR:-}/debug/diskm" ]; then
  cp "$CARGO_TARGET_DIR/debug/diskm" "$binary"
else
  echo 'provide DISKM_TEST_PACKAGE_BINARY or built CI candidate' >&2; exit 2
fi
chmod +x "$binary"
os=$(uname -s); arch=$(uname -m)
case "$os" in Darwin) os_name=darwin ;; Linux) os_name=linux ;; *) exit 2 ;; esac
case "$arch" in arm64|aarch64) cpu=arm64 ;; x86_64) cpu=x86_64 ;; *) exit 2 ;; esac
identity=""
if [ "$os" = Darwin ]; then
  if [ -n "${DISKM_CODESIGN_IDENTITY:-}" ] && [ "${DISKM_CODESIGN_IDENTITY:-}" != - ]; then
    identity=$DISKM_CODESIGN_IDENTITY
  elif security find-identity -v -p codesigning 2>/dev/null | grep -q 'Apple Development'; then
    identity='Apple Development'
  fi
  if [ -z "$identity" ]; then
    echo 'signed macOS package proof unverified: no Apple Development signing identity available in this runner'
    digest=$(shasum -a 256 "$binary" | awk '{print $1}')
    sha=$(git -C "$repo" rev-parse HEAD)
    for bad in traversal revision; do
      python3 - "$work/$bad.json" "$os_name" "$cpu" "$sha" "$digest" "$bad" <<'PY3'
import json, sys
path, os_name, cpu, sha, digest, bad = sys.argv[1:]
doc = {"schema_version":1,"os":os_name,"architecture":cpu,"provenance":"clean-ci-independent-build",
       "source_sha":"../" if bad == "revision" else sha,"binary":"../legacy/diskm" if bad == "traversal" else "diskm","binary_sha256":digest}
open(path,"w").write(json.dumps(doc))
PY3
      bad_sha=$(shasum -a 256 "$work/$bad.json" | awk '{print $1}')
      if HOME="$home" DISK_MAGICIAN_STATE_DIR="$state" "$repo/scripts/deploy_native.sh" \
        --package "$package" --manifest "$work/$bad.json" --manifest-sha256 "$bad_sha" >/dev/null 2>&1; then
        echo "invalid $bad manifest accepted" >&2; exit 1
      fi
    done
    # Keep the signing verification enforced: an unsigned package must be
    # rejected by the installer rather than silently accepted.
    python3 - "$work/unsigned.json" "$os_name" "$cpu" "$sha" "$digest" <<'PY2'
import json, sys
path, os_name, cpu, sha, digest = sys.argv[1:]
open(path, "w").write(json.dumps({"schema_version": 1, "os": os_name, "architecture": cpu,
  "provenance": "clean-ci-independent-build", "source_sha": sha,
  "binary": "diskm", "binary_sha256": digest, "codesign_identity": "missing-identity"}))
PY2
    unsigned_sha=$(shasum -a 256 "$work/unsigned.json" | awk '{print $1}')
    if HOME="$home" DISK_MAGICIAN_STATE_DIR="$state" "$repo/scripts/deploy_native.sh" \
      --package "$package" --manifest "$work/unsigned.json" --manifest-sha256 "$unsigned_sha" >/dev/null 2>&1; then
      echo 'unsigned macOS package unexpectedly accepted' >&2; exit 1
    fi
    echo 'macOS signing rejection verified; positive signed install remains unverified'
    exit 0
  else
    codesign --force --timestamp=none --sign "$identity" --identifier com.jleechanorg.disk-magician "$binary" >/dev/null
  fi
fi
digest=$(shasum -a 256 "$binary" | awk '{print $1}')
sha=${DISKM_TEST_SOURCE_SHA:-$(git -C "$repo" rev-parse HEAD)}
python3 - "$work/manifest.json" "$os_name" "$cpu" "$sha" "$digest" "${identity:-}" <<'PY'
import json, sys
path, os_name, cpu, sha, digest, identity = sys.argv[1:]
doc = {"schema_version": 1, "os": os_name, "architecture": cpu,
       "provenance": "clean-ci-independent-build", "source_sha": sha,
       "binary": "diskm", "binary_sha256": digest, "version": "0.3.0"}
if identity: doc["codesign_identity"] = identity
open(path, "w").write(json.dumps(doc, sort_keys=True))
PY
manifest_sha=$(shasum -a 256 "$work/manifest.json" | awk '{print $1}')
for pair in 'traversal ../legacy/diskm' 'revision invalid'; do
  set -- $pair
  python3 - "$work/$1.json" "$os_name" "$cpu" "$sha" "$digest" "$1" <<'PY3'
import json, sys
path, os_name, cpu, sha, digest, bad = sys.argv[1:]
doc = {"schema_version":1,"os":os_name,"architecture":cpu,"provenance":"clean-ci-independent-build",
       "source_sha":"../" if bad == "revision" else sha,"binary":"../legacy/diskm" if bad == "traversal" else "diskm","binary_sha256":digest}
open(path,"w").write(json.dumps(doc))
PY3
  bad_sha=$(shasum -a 256 "$work/$1.json" | awk '{print $1}')
  if HOME="$home" DISK_MAGICIAN_STATE_DIR="$state" "$repo/scripts/deploy_native.sh" \
    --package "$package" --manifest "$work/$1.json" --manifest-sha256 "$bad_sha" >/dev/null 2>&1; then
    echo "invalid $1 manifest accepted" >&2; exit 1
  fi
done
log="$work/legacy.log"
cat > "$work/legacy/diskm" <<SH
#!/bin/sh
echo "\$0 \$*" >> "$log"
exit 99
SH
chmod +x "$work/legacy/diskm"
cp "$work/legacy/diskm" "$work/legacy/disk-magician"
ln -s "$work/legacy/diskm" "$bin/diskm"
ln -s "$work/legacy/disk-magician" "$bin/disk-magician"
# Reject a corrupted digest manifest.
python3 - "$work/bad.json" "$os_name" "$cpu" "$sha" <<'PY'
import json, sys
path, os_name, cpu, sha = sys.argv[1:]
open(path, "w").write(json.dumps({"schema_version": 1, "os": os_name, "architecture": cpu,
  "provenance": "clean-ci-independent-build", "source_sha": sha,
  "binary": "diskm", "binary_sha256": "0" * 64}))
PY
bad_sha=$(shasum -a 256 "$work/bad.json" | awk '{print $1}')
if HOME="$home" DISK_MAGICIAN_STATE_DIR="$state" "$repo/scripts/deploy_native.sh" \
  --package "$package" --manifest "$work/bad.json" --manifest-sha256 "$bad_sha" >/dev/null 2>&1; then
  echo 'corrupted digest accepted' >&2; exit 1
fi
# Dry-run mode: verify package and manifest, then change no host state.
before_aliases="$(readlink "$bin/diskm")|$(readlink "$bin/disk-magician")"
before_release_present=$(test -e "$home/.local/libexec/diskm-releases" && echo yes || echo no)
before_receipt_present=$(test -e "$state/deployed.json" && echo yes || echo no)
HOME="$home" PATH="$work/legacy:$PATH" DISK_MAGICIAN_STATE_DIR="$state" \
  "$repo/scripts/deploy_native.sh" --package "$package" --manifest "$work/manifest.json" \
  --manifest-sha256 "$manifest_sha" --check >/dev/null
[ "$before_aliases" = "$(readlink "$bin/diskm")|$(readlink "$bin/disk-magician")" ]
[ "$before_release_present" = "$(test -e "$home/.local/libexec/diskm-releases" && echo yes || echo no)" ]
[ "$before_receipt_present" = "$(test -e "$state/deployed.json" && echo yes || echo no)" ]
# Install from clean fixture state with legacy failure stubs on PATH and aliases.
HOME="$home" PATH="$work/legacy:$PATH" DISK_MAGICIAN_STATE_DIR="$state" \
  "$repo/scripts/deploy_native.sh" --package "$package" --manifest "$work/manifest.json" \
  --manifest-sha256 "$manifest_sha" >/dev/null
[ -L "$bin/diskm" ] && [ -L "$bin/disk-magician" ]
[ "$(readlink "$bin/diskm")" = "$(readlink "$bin/disk-magician")" ]
for alias in diskm disk-magician; do
  HOME="$home" "$bin/$alias" --help >/dev/null
  set +e
  HOME="$home" "$bin/$alias" bogus-command >/dev/null 2>&1
  code=$?
  set -e
  [ "$code" -eq 2 ] || { echo "bad exit $code from $alias" >&2; exit 1; }
done
if [ -e "$log" ]; then echo 'legacy executable invoked' >&2; cat "$log" >&2; exit 1; fi
echo 'independent install proof passed with zero legacy calls'
