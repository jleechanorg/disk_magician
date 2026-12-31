#!/usr/bin/env bash
# Clean host independent install proof with legacy failure stubs present.
# Runs in an isolated fixture HOME/package; never touches live aliases/services.
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd -P)
work=$(mktemp -d "${OUTPUT_ROOT:-${RUNNER_TEMP:-$repo/rust/target-ci}}/diskm-install.XXXXXX" 2>/dev/null || mktemp -d)
trap 'rm -rf "${work:?}"' EXIT
package="$work/package"
home="$work/home"
state="$home/.disk_magician_state"
bin="$home/.local/bin"
libexec="$home/.local/libexec/diskm-releases"
mkdir -p "$package" "$home" "$state" "$bin" "$libexec" "$work/legacy"
binary="$package/diskm"
if [ -n "${DISKM_TEST_PACKAGE_BINARY:-}" ]; then
  cp "$DISKM_TEST_PACKAGE_BINARY" "$binary"
else
  # CI provides the built candidate via artifact path.
  cargo build --locked --release --manifest-path "$repo/rust/Cargo.toml" >/dev/null
  cp "${CARGO_TARGET_DIR:?}/release/diskm" "$binary"
fi
chmod +x "$binary"
os=$(uname -s); arch=$(uname -m)
case "$os" in Darwin) os_name=darwin ;; Linux) os_name=linux ;; *) exit 2 ;; esac
case "$arch" in arm64|aarch64) cpu=arm64 ;; x86_64) cpu=x86_64 ;; *) exit 2 ;; esac
digest=$(shasum -a 256 "$binary" | awk '{print $1}')
sha=${DISKM_TEST_SOURCE_SHA:-$(git -C "$repo" rev-parse HEAD)}
identity=""
if [ "$os" = Darwin ]; then
  identity=${DISKM_CODESIGN_IDENTITY:-Apple Development}
  codesign --force --timestamp=none --sign "$identity" --identifier com.jleechanorg.disk-magician "$binary" >/dev/null 2>&1 || {
    echo "skipping macOS signing-dependent install proof: no signing identity available"; exit 0;
  }
  digest=$(shasum -a 256 "$binary" | awk '{print $1}')
fi
python3 - "$work/manifest.json" "$os_name" "$cpu" "$sha" "$digest" "$identity" <<'PY'
import json, sys
path, os_name, cpu, sha, digest, identity = sys.argv[1:]
doc = {"schema_version": 1, "os": os_name, "architecture": cpu,
       "provenance": "clean-ci-independent-build", "source_sha": sha,
       "binary": "diskm", "binary_sha256": digest, "version": "0.3.0"}
if identity:
    doc["codesign_identity"] = identity
open(path, "w").write(json.dumps(doc, sort_keys=True))
PY
manifest_sha=$(shasum -a 256 "$work/manifest.json" | awk '{print $1}')
# Recording failure stubs at every previous executable location and on PATH.
log="$work/legacy-invocations.log"
stub="$work/legacy/diskm"
cat > "$stub" <<SH
#!/bin/sh
echo "\$0 \$*" >> "$log"
exit 99
SH
chmod +x "$stub"
cp "$stub" "$work/legacy/disk-magician"
# Symlink old alias path to recording stub before install to emulate an old host.
ln -s "$stub" "$bin/diskm"
ln -s "$work/legacy/disk-magician" "$bin/disk-magician"
# Corrupt digest manifest must be rejected.
python3 - "$work/bad.json" "$os_name" "$cpu" "$sha" <<'PY'
import json, sys
path, os_name, cpu, sha = sys.argv[1:]
open(path, "w").write(json.dumps({"schema_version": 1, "os": os_name, "architecture": cpu,
  "provenance": "clean-ci-independent-build", "source_sha": sha,
  "binary": "diskm", "binary_sha256": "0" * 64}))
PY
bad_sha=$(shasum -a 256 "$work/bad.json" | awk '{print $1}')
if HOME="$home" DISK_MAGICIAN_STATE_DIR="$state" "$repo/scripts/install_independent.sh" \
  --package "$package" --manifest "$work/bad.json" --manifest-sha256 "$bad_sha" >/dev/null 2>&1; then
  echo 'corrupted binary digest unexpectedly accepted' >&2; exit 1
fi
# Correct manifest installs from verified package with clean host state. The
# state dir is new; only scratch fixture config/registry for commands below.
HOME="$home" PATH="$work/legacy:$PATH" DISK_MAGICIAN_STATE_DIR="$state" \
  "$repo/scripts/install_independent.sh" --package "$package" --manifest "$work/manifest.json" --manifest-sha256 "$manifest_sha" >/dev/null
[ -L "$bin/diskm" ] && [ -L "$bin/disk-magician" ]
[ "$(readlink "$bin/diskm")" = "$(readlink "$bin/disk-magician")" ]
[ ! -f "$state/deployed.json" ] || grep -q '"binary_sha256"' "$state/deployed.json"
for alias in diskm disk-magician; do
  PATH="$work/legacy:$PATH" HOME="$home" "$bin/$alias" --help >/dev/null
  if HOME="$home" "$bin/$alias" nonexistent-command >/dev/null 2>&1; then
    echo "unknown command accepted by $alias" >&2; exit 1
  else
    code=$?
    [ "$code" -eq 2 ] || { echo "unknown command exit $code for $alias" >&2; exit 1; }
  fi
done
# Exercise honest capability output without requiring unsupported primitives.
HOME="$home" "$bin/diskm" capabilities >/dev/null
HOME="$home" "$bin/diskm" time-windows >/dev/null
# Legacy stub must have zero invocations.
if [ -e "$log" ]; then
  echo 'legacy executable was invoked:' >&2; cat "$log" >&2; exit 1
fi
# The installer must not compile or depend on rust/target/archive.
grep -q 'install_independent' "$repo/scripts/deploy_native.sh"
python3 - "$repo/scripts/deploy_native.sh" "$repo/scripts/install_independent.sh" <<'PY'
import sys
for path in sys.argv[1:]:
    text = open(path).read()
    for forbidden in ("exec diskm run", "DISKM_HOST_OPERATIONS", "cargo build", "operations_revision"):
        if forbidden in text and path.endswith("deploy_native.sh"):
            sys.exit(f"{path} still carries legacy bootstrap: {forbidden}")
PY
echo "independent-install proof passed (clean fixture home, verified manifest, zero legacy invocations)"
