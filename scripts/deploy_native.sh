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
[ -d "$package" ] && [ -f "$manifest" ] || { echo 'package or manifest unavailable' >&2; exit 2; }
[ "$(shasum -a 256 "$manifest" | awk '{print $1}')" = "$digest" ] || { echo 'manifest digest mismatch' >&2; exit 1; }
state=${state_dir:-${DISK_MAGICIAN_STATE_DIR:-$HOME/.disk_magician_state}}
python3 - "$package" "$manifest" "$check" "$state" "$(uname -s)" "$(uname -m)" <<'PY'
import datetime, hashlib, json, os, pathlib as pl, shutil, subprocess, sys
P = pl.Path; pkg, mf, check, state, system, machine = sys.argv[1:]
doc = json.loads(P(mf).read_text())
osn = {"Darwin":"darwin","Linux":"linux"}.get(system, system)
arch = {"arm64":"arm64","aarch64":"arm64","x86_64":"x86_64"}.get(machine, machine)
if doc.get("schema_version") != 1 or doc.get("os") != osn or doc.get("architecture") != arch: sys.exit("manifest platform or architecture mismatch")
if doc.get("provenance") != "clean-ci-independent-build": sys.exit("manifest provenance is not an independent clean CI build")
dig, rev = doc.get("binary_sha256",""), doc.get("source_sha","")
if len(dig) != 64 or any(c not in "0123456789abcdef" for c in dig) or len(rev) != 40: sys.exit("manifest digest or revision invalid")
cand = P(pkg) / doc.get("binary","diskm")
if not cand.is_file() or hashlib.sha256(cand.read_bytes()).hexdigest() != dig: sys.exit("package binary missing or digest mismatch")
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
    tmp = rel.with_name("." + rel.name + ".next." + str(os.getpid())); shutil.copyfile(cand, tmp); tmp.chmod(0o755); os.replace(tmp, rel)
if hashlib.sha256(rel.read_bytes()).hexdigest() != dig: sys.exit("installed release digest mismatch")
bindir = home / ".local/bin"; bindir.mkdir(parents=True, exist_ok=True)
for alias in ("diskm","disk-magician"):
    tmp = bindir / ("." + alias + ".next." + str(os.getpid()))
    try: tmp.unlink()
    except FileNotFoundError: pass
    tmp.symlink_to(rel); os.replace(tmp, bindir / alias)
statedir = P(state); statedir.mkdir(parents=True, exist_ok=True); receipt = statedir / "deployed.json"
value = {"binary_path":str(bindir/"diskm"),"binary_sha256":dig,"source_sha":rev,"installed_version":doc.get("version","0.3.0"),"deployed_at":datetime.datetime.now(datetime.timezone.utc).isoformat()}
tmp = receipt.with_name(receipt.name + ".next." + str(os.getpid())); tmp.write_text(json.dumps(value, sort_keys=True) + "\n"); os.replace(tmp, receipt)
print(json.dumps({"installed":True,"revision":rev,"binary_sha256":dig}))
PY
