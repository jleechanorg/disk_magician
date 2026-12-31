#!/usr/bin/env bash
# Upgrade an installed host without reconfiguring its schedulers.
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
cd "$repo"
export CARGO_TARGET_DIR="${OUTPUT_ROOT:?}/target"
metadata="${DISK_MAGICIAN_STATE_DIR:-$HOME/.disk_magician_state}/deployed.json"
native="$HOME/.local/libexec/diskm-native"
sha=$(git rev-parse HEAD)
platform=$(uname -s)
# Pin the verified operations binary. Never depend on the mutable CLI alias.
operations=$(python3 - "$metadata" "$native" "$platform" <<'PY'
import hashlib, json, pathlib, sys
metadata, native, platform = sys.argv[1:]
d = json.loads(pathlib.Path(metadata).read_text())
sha = d.get("operations_revision", d["source_sha"])
digest = d.get("operations_sha256", d["binary_sha256"])
path = pathlib.Path(native) / sha / ("diskm-" + digest if platform == "Darwin" else "diskm")
if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
    sys.exit("installed native operations do not match their receipt")
print(path)
PY
)
export DISKM_HOST_OPERATIONS="$operations"
cargo build --locked --release --manifest-path rust/Cargo.toml
candidate="$CARGO_TARGET_DIR/release/diskm"
if [[ $platform == Darwin ]]; then
  identity=${DISKM_CODESIGN_IDENTITY:-Apple Development}
  [[ $identity != - ]]
  codesign --force --timestamp=none --sign "$identity" --identifier com.jleechanorg.disk-magician "$candidate"
  codesign --verify --strict "$candidate"
  requirement() { codesign -d -r- "$1" 2>&1 | sed -n 's/^designated => //p'; }
  old=$(requirement "$HOME/.local/bin/diskm")
  [[ -n $old && $(requirement "$candidate") == "$old" ]]
fi
"$candidate" inventory rust/src >/dev/null
"$candidate" review >/dev/null
"$candidate" operations-help | grep -F -- '--outputs' >/dev/null
"$candidate" time-windows >/dev/null
"$candidate" volume verify-mount "$("$candidate" volume path scratch)"
digest=$(shasum -a 256 "$candidate" | awk '{print $1}')
printf 'candidate=%s sha256=%s operations=%s\n' "$sha" "$digest" "$operations"
[[ ${3:-} != --check ]] || exit 0
git diff-index --quiet HEAD --
[[ $(git rev-parse HEAD) == "$sha" && $(git ls-remote origin refs/heads/main | cut -f1) == "$sha" ]]
python3 - "$candidate" "$digest" "$sha" "$metadata" "$native" "$platform" "$operations" <<'PY'
import datetime, hashlib, json, os, pathlib, shutil, subprocess, sys
candidate, digest, sha, metadata, native, platform, operations = sys.argv[1:]
receipt = pathlib.Path(metadata)
old = json.loads(receipt.read_text())
def location(revision, checksum):
    return pathlib.Path(native) / revision / ("diskm-" + checksum if platform == "Darwin" else "diskm")
def check(path, checksum):
    if hashlib.sha256(path.read_bytes()).hexdigest() != checksum:
        sys.exit("release digest mismatch")
previous = location(old["source_sha"], old["binary_sha256"])
check(previous, old["binary_sha256"])
if str(location(old.get("operations_revision",old["source_sha"]),
                old.get("operations_sha256",old["binary_sha256"]))) != operations:
    sys.exit("host operations changed during build")
release = location(sha, digest)
release.parent.mkdir(exist_ok=True)
cli = pathlib.Path.home() / ".local/bin/diskm"
alias = cli.with_name("disk-magician")
for path in (cli,alias):
    check(path, old["binary_sha256"])
def install(source, dest):
    tmp = dest.with_name("." + dest.name + ".next-" + str(os.getpid()))
    if platform == "Darwin" or dest == release:
        with tmp.open("xb") as out, source.open("rb") as inp:
            shutil.copyfileobj(inp, out)
        tmp.chmod(0o755)
        if platform == "Darwin":
            subprocess.run(["codesign","--verify","--strict",tmp],check=True)
    else:
        tmp.symlink_to(source)
    tmp.replace(dest)
if not release.exists():
    install(pathlib.Path(candidate),release)
check(release,digest)
updated = dict(old, binary_path=str(cli), binary_sha256=digest, source_sha=sha,
    installed_version="0.2.0", deployed_at=datetime.datetime.now(datetime.timezone.utc).isoformat(),
    operations_revision=old.get("operations_revision", old["source_sha"]),
    operations_sha256=old.get("operations_sha256", old["binary_sha256"]),
    previous_source_sha=old["source_sha"], previous_installed_version=old["installed_version"],
    previous_binary_path=str(previous))
tmp = receipt.with_name("deployed.next-" + str(os.getpid()))
with tmp.open("x") as out:
    json.dump(updated, out, sort_keys=True)
targets = [cli, alias] if platform == "Linux" else [cli]
try:
    for target in targets:
        install(release,target)
    for path in (cli,alias):
        check(path,digest)
        subprocess.run([path,"time-windows"],stdout=subprocess.DEVNULL,check=True)
    tmp.replace(receipt)
except BaseException:
    for target in targets:
        install(previous,target)
    raise
PY
