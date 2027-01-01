#!/usr/bin/env bash
# Independent installer: verify a prebuilt package manifest; never compile or run an old binary.
set -euo pipefail
package= manifest= digest= check=0 state_dir=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --package) package=${2:-}; shift 2 ;;
    --manifest) manifest=${2:-}; shift 2 ;;
    --manifest-sha256) digest=${2:-}; shift 2 ;;
    --state-dir) state_dir=${2:-}; shift 2 ;;
    --check) check=1; shift ;;
    -h|--help) echo 'usage: deploy_native.sh --package DIR --manifest FILE --manifest-sha256 HEX [--check]'; exit 0 ;;
    *) echo 'invalid argument' >&2; exit 2 ;;
  esac
done
[ -n "$package" ] && [ -n "$manifest" ] && [[ $digest =~ ^[0-9a-f]{64}$ ]] || { echo 'verified package, manifest and digest required' >&2; exit 2; }
state=${state_dir:-${DISK_MAGICIAN_STATE_DIR:-$HOME/.disk_magician_state}}
python3 - "$package" "$manifest" "$check" "$state" "$(uname -s)" "$(uname -m)" "$digest" <<'PY'
import datetime, hashlib, json, os, pathlib as pl, re, shutil, subprocess, sys
P = pl.Path; pkg, mf, check, state, system, machine, expected = sys.argv[1:]
raw = P(mf).read_bytes(); doc = json.loads(raw)
if hashlib.sha256(raw).hexdigest() != expected: sys.exit("manifest digest mismatch or changed during verification")
osn = {"Darwin":"darwin","Linux":"linux"}.get(system, system)
arch = {"arm64":"arm64","aarch64":"arm64","x86_64":"x86_64"}.get(machine, machine)
if doc.get("schema_version") != 1 or doc.get("os") != osn or doc.get("architecture") != arch or doc.get("provenance") != "clean-ci-independent-build": sys.exit("manifest platform or provenance mismatch")
dig, rev = doc.get("binary_sha256",""), doc.get("source_sha","")
if not re.fullmatch(r"[0-9a-f]{64}", dig) or not re.fullmatch(r"[0-9a-f]{40}", rev) or doc.get("binary") != "diskm": sys.exit("manifest binary, digest or revision invalid")
cand = P(pkg).resolve() / "diskm"
if cand.is_symlink() or not cand.is_file() or not os.access(cand, os.X_OK) or hashlib.sha256(cand.read_bytes()).hexdigest() != dig: sys.exit("package binary missing or digest mismatch")
home = P(os.environ["HOME"]); rel = home / ".local/libexec/diskm-releases" / rev / ("diskm-" + dig if osn == "darwin" else "diskm")
if osn == "darwin":
    ident = doc.get("codesign_identity", "")
    if not ident: sys.exit("macOS signing identity required")
    if subprocess.run(["codesign","--verify","--strict",str(cand)], capture_output=True).returncode: sys.exit("macOS signature verification failed")
    req = subprocess.run(["codesign","-d","-r-",str(cand)], capture_output=True, text=True)
    if ident not in req.stderr + req.stdout: sys.exit("macOS signing identity mismatch")
if check == "1": print(json.dumps({"verified":True,"revision":rev,"binary_sha256":dig})); raise SystemExit(0)
rel.parent.mkdir(parents=True, exist_ok=True)
if not rel.is_file() or hashlib.sha256(rel.read_bytes()).hexdigest() != dig:
    tmp = rel.with_name("." + rel.name + ".next." + str(os.getpid()))
    with tmp.open("xb") as f: shutil.copyfileobj(cand.open("rb"), f); f.flush(); os.fsync(f.fileno())
    tmp.chmod(0o755); os.replace(tmp, rel)
if hashlib.sha256(rel.read_bytes()).hexdigest() != dig: sys.exit("installed release digest mismatch")
bindir = home / ".local/bin"; bindir.mkdir(parents=True, exist_ok=True)
for alias in ("diskm","disk-magician"):
    tmp = bindir / ("." + alias + ".next." + str(os.getpid()))
    tmp.symlink_to(rel); os.replace(tmp, bindir / alias)
statedir = P(state); statedir.mkdir(parents=True, exist_ok=True); receipt = statedir / "deployed.json"
value = {"binary_path":str(bindir/"diskm"),"binary_sha256":dig,"source_sha":rev,"installed_version":doc.get("version","0.3.0"),"deployed_at":datetime.datetime.now(datetime.timezone.utc).isoformat()}
tmp = receipt.with_name(receipt.name + ".next." + str(os.getpid()))
with tmp.open("x") as f: f.write(json.dumps(value, sort_keys=True) + "\n"); f.flush(); os.fsync(f.fileno())
os.replace(tmp, receipt)
print(json.dumps({"installed":True,"revision":rev,"binary_sha256":dig}))
PY
