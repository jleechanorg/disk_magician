#!/usr/bin/env bash
# Independent Disk Magician installer: verifies a prebuilt package and manifest.
# It never compiles, never consults prior receipts and never invokes an old binary.
set -euo pipefail
package= manifest= manifest_sha= check=0 state_dir=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --package) package=${2:-}; shift 2 ;;
    --manifest) manifest=${2:-}; shift 2 ;;
    --manifest-sha256) manifest_sha=${2:-}; shift 2 ;;
    --state-dir) state_dir=${2:-}; shift 2 ;;
    --check) check=1; shift ;;
    -h|--help) echo 'usage: deploy_native.sh --package DIR --manifest FILE --manifest-sha256 HEX [--check] [--state-dir DIR]'; exit 0 ;;
    *) echo 'invalid argument' >&2; exit 2 ;;
  esac
done
[ -n "$package" ] && [ -n "$manifest" ] && [[ $manifest_sha =~ ^[0-9a-f]{64}$ ]] || {
  echo 'verified package, manifest and manifest digest are required' >&2; exit 2;
}
[ -d "$package" ] && [ -f "$manifest" ] || { echo 'package or manifest unavailable' >&2; exit 2; }
[ "$(shasum -a 256 "$manifest" | awk '{print $1}')" = "$manifest_sha" ] || {
  echo 'manifest digest mismatch' >&2; exit 1;
}
state=${state_dir:-${DISK_MAGICIAN_STATE_DIR:-$HOME/.disk_magician_state}}
python3 - "$package" "$manifest" "$check" "$state" "$(uname -s)" "$(uname -m)" <<'PY'
import datetime, hashlib, json, os, pathlib, shutil, subprocess, sys
package, manifest, check, state, os_name, arch = sys.argv[1:]
doc = json.loads(pathlib.Path(manifest).read_text())
os_name = {"Darwin": "darwin", "Linux": "linux"}.get(os_name, os_name)
arch = {"arm64": "arm64", "aarch64": "arm64", "x86_64": "x86_64"}.get(arch, arch)
if doc.get("schema_version") != 1 or doc.get("os") != os_name or doc.get("architecture") != arch:
    sys.exit("manifest platform or architecture mismatch")
if doc.get("provenance") != "clean-ci-independent-build":
    sys.exit("manifest provenance is not an independent clean CI build")
digest = doc.get("binary_sha256", "")
revision = doc.get("source_sha", "")
if len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest) or len(revision) != 40:
    sys.exit("manifest digest or revision invalid")
candidate = pathlib.Path(package) / doc.get("binary", "diskm")
if not candidate.is_file() or hashlib.sha256(candidate.read_bytes()).hexdigest() != digest:
    sys.exit("package binary missing or digest mismatch")
home = pathlib.Path(os.environ["HOME"])
release = home / ".local/libexec/diskm-releases" / revision / ("diskm-" + digest if os_name == "darwin" else "diskm")
if os_name == "darwin":
    identity = doc.get("codesign_identity", "")
    if not identity:
        sys.exit("macOS signing identity required")
    if subprocess.run(["codesign", "--verify", "--strict", str(candidate)], capture_output=True).returncode:
        sys.exit("macOS signature verification failed")
    req = subprocess.run(["codesign", "-d", "-r-", str(candidate)], capture_output=True, text=True)
    if identity not in (req.stderr + req.stdout):
        sys.exit("macOS signing identity mismatch")
if check == "1":
    print(json.dumps({"verified": True, "revision": revision, "binary_sha256": digest}))
    raise SystemExit(0)
release.parent.mkdir(parents=True, exist_ok=True)
if not release.is_file() or hashlib.sha256(release.read_bytes()).hexdigest() != digest:
    tmp = release.with_name("." + release.name + ".next." + str(os.getpid()))
    shutil.copyfile(candidate, tmp)
    tmp.chmod(0o755)
    os.replace(tmp, release)
if hashlib.sha256(release.read_bytes()).hexdigest() != digest:
    sys.exit("installed release digest mismatch")
bindir = home / ".local/bin"
bindir.mkdir(parents=True, exist_ok=True)
for alias in ("diskm", "disk-magician"):
    target = bindir / alias
    tmp = bindir / ("." + alias + ".next." + str(os.getpid()))
    try: tmp.unlink()
    except FileNotFoundError: pass
    tmp.symlink_to(release)
    os.replace(tmp, target)
statedir = pathlib.Path(state)
statedir.mkdir(parents=True, exist_ok=True)
receipt = statedir / "deployed.json"
value = {}
try:
    value = json.loads(receipt.read_text())
    if not isinstance(value, dict): value = {}
except (OSError, ValueError): pass
value = {k: v for k, v in value.items() if k not in ("operations_revision", "operations_sha256")}
value.update({"binary_path": str(bindir / "diskm"), "binary_sha256": digest,
              "source_sha": revision, "installed_version": doc.get("version", "0.3.0"),
              "deployed_at": datetime.datetime.now(datetime.timezone.utc).isoformat()})
tmp = receipt.with_name(receipt.name + ".next." + str(os.getpid()))
tmp.write_text(json.dumps(value, sort_keys=True) + "\n")
os.replace(tmp, receipt)
print(json.dumps({"installed": True, "revision": revision, "binary_sha256": digest}))
PY
