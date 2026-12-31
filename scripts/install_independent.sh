#!/usr/bin/env bash
# Verified independent Disk Magician installer.
# Installs a prebuilt release only after checking its authenticated manifest,
# provenance, architecture, platform and digest. It never compiles, never
# invokes a previous-generation executable and never invokes `diskm` from PATH.
set -euo pipefail
usage() {
  printf '%s\n' 'Usage: scripts/install_independent.sh --package DIR --manifest FILE --manifest-sha256 HEX [--check] [--state-dir DIR]' >&2
}
package= manifest= manifest_sha= check=0 state_dir=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --package) package=${2:-}; shift 2 ;;
    --manifest) manifest=${2:-}; shift 2 ;;
    --manifest-sha256) manifest_sha=${2:-}; shift 2 ;;
    --state-dir) state_dir=${2:-}; shift 2 ;;
    --check) check=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage; exit 2 ;;
  esac
done
[ -n "$package" ] && [ -n "$manifest" ] && [ -n "$manifest_sha" ] || { usage; exit 2; }
[[ $manifest_sha =~ ^[0-9a-f]{64}$ ]] || { echo 'manifest digest must be 64 hex characters' >&2; exit 2; }
[ -f "$manifest" ] && [ -d "$package" ] || { echo 'package or manifest missing' >&2; exit 2; }
actual_manifest_sha=$(shasum -a 256 "$manifest" | awk '{print $1}')
[ "$actual_manifest_sha" = "$manifest_sha" ] || { echo 'manifest digest mismatch (independent digest required)' >&2; exit 1; }
platform=$(uname -s)
arch=$(uname -m)
case "$platform" in Darwin) os=darwin ;; Linux) os=linux ;; *) echo "unsupported platform: $platform" >&2; exit 2 ;; esac
case "$arch" in arm64|aarch64) cpu=arm64 ;; x86_64) cpu=x86_64 ;; *) echo "unsupported architecture: $arch" >&2; exit 2 ;; esac
home_real=$(cd "$HOME" && pwd -P)
state=${state_dir:-${DISK_MAGICIAN_STATE_DIR:-$home_real/.disk_magician_state}}
python3 - "$manifest" "$package" "$os" "$cpu" "$state" "$check" "$home_real" <<'PY'
import datetime, hashlib, json, os, pathlib, shutil, subprocess, sys
manifest_path, package, os_name, cpu, state, check, home = sys.argv[1:]
doc = json.loads(pathlib.Path(manifest_path).read_text())
if doc.get("schema_version") != 1:
    sys.exit("unsupported manifest schema_version")
if doc.get("os") != os_name or doc.get("architecture") != cpu:
    sys.exit(f"manifest platform/architecture mismatch: {doc.get('os')}/{doc.get('architecture')}")
if doc.get("provenance") != "clean-ci-independent-build":
    sys.exit("manifest provenance is not an independent clean CI build")
binary_name = doc.get("binary", "diskm")
digest = doc.get("binary_sha256", "")
if not isinstance(digest, str) or len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest):
    sys.exit("invalid binary digest in manifest")
candidate = pathlib.Path(package) / binary_name
if not candidate.is_file():
    sys.exit("package binary missing")
actual = hashlib.sha256(candidate.read_bytes()).hexdigest()
if actual != digest:
    sys.exit("package binary digest mismatch")
if os_name == "darwin":
    identity = doc.get("codesign_identity")
    if not identity:
        sys.exit("macOS manifest missing signing identity")
    verify = subprocess.run(
        ["codesign", "--verify", "--strict", str(candidate)],
        capture_output=True, text=True,
    )
    if verify.returncode != 0:
        sys.exit("macOS signature verification failed")
    req = subprocess.run(
        ["codesign", "-d", "-r-", str(candidate)],
        capture_output=True, text=True,
    )
    if identity not in (req.stderr + req.stdout):
        sys.exit("macOS signing identity mismatch")
revision = doc.get("source_sha", "")
if not isinstance(revision, str) or len(revision) != 40:
    sys.exit("manifest missing source revision")
libexec = pathlib.Path(home) / ".local/libexec/diskm-releases" / revision
release = libexec / ("diskm-" + digest if os_name == "darwin" else "diskm")
if check == "1":
    print(json.dumps({"verified": True, "revision": revision, "binary_sha256": digest, "platform": os_name, "architecture": cpu, "release": str(release)}))
    raise SystemExit(0)
libexec.mkdir(parents=True, exist_ok=True)
if not release.is_file() or hashlib.sha256(release.read_bytes()).hexdigest() != digest:
    tmp = release.with_name("." + release.name + ".next." + str(os.getpid()))
    shutil.copyfile(candidate, tmp)
    tmp.chmod(0o755)
    os.replace(tmp, release)
if hashlib.sha256(release.read_bytes()).hexdigest() != digest:
    sys.exit("installed release digest mismatch")
bindir = pathlib.Path(home) / ".local/bin"
bindir.mkdir(parents=True, exist_ok=True)
old_aliases = {}
for alias in ("diskm", "disk-magician"):
    target = bindir / alias
    if target.exists() or target.is_symlink():
        old_aliases[str(target)] = os.readlink(target) if target.is_symlink() else "file"
    tmp_link = bindir / ("." + alias + ".next." + str(os.getpid()))
    try:
        tmp_link.unlink()
    except FileNotFoundError:
        pass
    tmp_link.symlink_to(release)
    os.replace(tmp_link, target)
if os_name == "darwin":
    stable = bindir / "diskm"
    if not stable.is_file() or stable.is_symlink():
        sys.exit("stable Mac executable missing")
    if subprocess.run(["codesign", "--verify", "--strict", str(stable)], capture_output=True).returncode != 0:
        for alias in ("diskm", "disk-magician"):
            target = bindir / alias
            if str(target) in old_aliases and old_aliases[str(target)] != "file":
                tmp = bindir / ("." + alias + ".rollback." + str(os.getpid()))
                try: tmp.unlink()
                except FileNotFoundError: pass
                tmp.symlink_to(old_aliases[str(target)])
                os.replace(tmp, target)
        sys.exit("stable Mac executable signature check failed")
state_path = pathlib.Path(state)
state_path.mkdir(parents=True, exist_ok=True)
receipt = state_path / "deployed.json"
value = {}
try:
    value = json.loads(receipt.read_text())
except (OSError, ValueError):
    value = {}
value = {k: v for k, v in value.items() if k not in ("operations_revision", "operations_sha256")}
value.update({
    "binary_path": str(bindir / "diskm"),
    "binary_sha256": digest,
    "source_sha": revision,
    "installed_version": doc.get("version", "0.3.0"),
    "deployed_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
})
tmp = receipt.with_name(receipt.name + ".next." + str(os.getpid()))
tmp.write_text(json.dumps(value, sort_keys=True) + "\n")
os.replace(tmp, receipt)
print(json.dumps({"installed": True, "revision": revision, "binary_sha256": digest, "release": str(release)}))
PY
