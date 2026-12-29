#!/usr/bin/env bash
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd -P)
test "${DISKM_MANAGED_RUN:-}" = 1
: "${OUTPUT_ROOT:?run this test through diskm run}"
fake="$OUTPUT_ROOT/deploy-native-test"
mkdir -p "$fake/bin" "$fake/home/Scratch/runs" "$fake/home/.local/bin" "$fake/home/.disk_magician_state" "$fake/home/.config/systemd/user" "$fake/run-roots"
export HOME="$fake/home"
export DISKM_DEPLOY_TEST_ROOT="$fake"
export DISKM_RUN_LOG="$fake/run.log"
export BASH_ENV=/dev/null
: > "$DISKM_RUN_LOG"
DISKM_DEPLOY_TEST_BUDGET_BYTES=1048576

python3 - "$fake/windows.json" "$repo" <<'PY'
import json, re, sys
from pathlib import Path
repo = Path(sys.argv[2])
names = set()
for path in [*repo.glob("systemd/*.in"), *repo.glob("launchd/*.template")]:
    names.update(re.findall(r"@([A-Z_]+_SECONDS)@", path.read_text()))
Path(sys.argv[1]).write_text(json.dumps({name: 60 for name in names}))
PY

cat > "$fake/bin/diskm" <<'SH'
#!/usr/bin/env bash
case "$1" in
  run)
    if [ "${DISKM_MANAGED_RUN:-}" = 1 ]; then
      printf '%s\n' "deferred|nested_run|${*}" >> "$DISKM_RUN_LOG"
      exit 75
    fi
    shift
    repo= purpose= kind= budget=
    while [ "$#" -gt 0 ] && [ "$1" != -- ]; do
      case "$1" in
        --repo) repo=$2; shift 2 ;;
        --purpose) purpose=$2; shift 2 ;;
        --kind) kind=$2; shift 2 ;;
        --budget-bytes) budget=$2; shift 2 ;;
        *) exit 2 ;;
      esac
    done
    [ "$#" -gt 0 ] || exit 2
    shift
    case "$budget" in ''|*[!0-9]*) exit 75 ;; esac
    case "$budget" in *[1-9]*) ;; *) exit 75 ;; esac
    [ -n "$repo" ] && [ -n "$purpose" ] && [ "$kind" = build ] || exit 2
    [ "$#" -ge 3 ] && [[ "$1" == */scripts/deploy_native.sh ]] && [ "$2" = --budget-bytes ] && [ "$3" = "$budget" ] || exit 2
    count=$(($(wc -l < "$DISKM_RUN_LOG" 2>/dev/null || printf 0) + 1))
    root="$DISKM_DEPLOY_TEST_ROOT/run-roots/run-$count"
    case "$root" in "$OUTPUT_ROOT"/deploy-native-test/run-roots/*) ;; *) exit 75 ;; esac
    mkdir -p "$root"
    platform=${FAKE_PLATFORM:-Linux}
    printf 'start|%s|%s|%s|%s|%s|%s\n' "$repo" "$purpose" "$kind" "$budget" "$platform" "$root" >> "$DISKM_RUN_LOG"
    set +e
    OUTPUT_ROOT="$root" DISKM_RECORD_FILE="$root.records.jsonl" DISKM_MANAGED_RUN=1 DISKM_BUDGET_BYTES="$budget" CARGO_TARGET_DIR="$root/target" "$@"
    status=$?
    set -e
    printf 'finish|%s|%s\n' "$root" "$status" >> "$DISKM_RUN_LOG"
    exit "$status"
    ;;
  time-windows) cat "$DISKM_DEPLOY_TEST_ROOT/windows.json" ;;
  *) exit 0 ;;
esac
SH
cat > "$fake/bin/cargo" <<'SH'
#!/usr/bin/env bash
if [ "${FAIL_BUILD:-0}" = 1 ]; then
  exit 1
fi
[ "${DISKM_MANAGED_RUN:-}" = 1 ]
[ -n "${OUTPUT_ROOT:-}" ]
test "$CARGO_TARGET_DIR" = "$OUTPUT_ROOT/target"
printf '%s|%s|%s\n' "$OUTPUT_ROOT" "$DISKM_MANAGED_RUN" "$CARGO_TARGET_DIR" >> "$DISKM_DEPLOY_TEST_ROOT/cargo.log"
mkdir -p "$CARGO_TARGET_DIR/release"
cat > "$CARGO_TARGET_DIR/release/diskm" <<'BIN'
#!/usr/bin/env bash
case "$1" in --help) echo "diskm scratch-sweep --outputs" ;; time-windows) cat "$DISKM_DEPLOY_TEST_ROOT/windows.json" ;; esac
BIN
chmod +x "$CARGO_TARGET_DIR/release/diskm"
SH
cat > "$fake/bin/git" <<'SH'
#!/usr/bin/env bash
if [ "$1" = -C ] && [ "${3:-}" = diff-index ]; then exit 0; fi
exec /usr/bin/git "$@"
SH
cat > "$fake/bin/systemctl" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$DISKM_DEPLOY_TEST_ROOT/systemctl.log"
if [ "$1" = --user ] && [ "$2" = is-active ]; then
  if [ -f "$DISKM_DEPLOY_TEST_ROOT/timer-active" ]; then exit 0; fi
  if [ "${FAKE_RETIRE_UNITS_ACTIVE:-0}" = 1 ] && [[ " ${*: -1} " == *" diskm-scratch-index.timer "* || " ${*: -1} " == *" diskm-scratch-index.service "* || " ${*: -1} " == *" diskm-cleanup-health.timer "* || " ${*: -1} " == *" diskm-cleanup-health.service "* ]]; then exit 0; fi
  exit 1
fi
if [ "$1" = --user ] && [ "$2" = is-enabled ]; then
  if [ "${FAKE_RETIRE_UNITS_ENABLED:-0}" = 1 ] && [[ " ${*: -1} " == *" diskm-scratch-index.timer "* || " ${*: -1} " == *" diskm-cleanup-health.timer "* ]]; then exit 0; fi
  exit 1
fi
if [ "${FAIL_ACTIVATION:-0}" = 1 ] && [ "$1" = --user ] && [ "$2" = try-restart ]; then
  rm -f "$DISKM_DEPLOY_TEST_ROOT/timer-active"
  exit 1
fi
if [ "${FAIL_FIRST_ENABLE:-0}" = 1 ] && [ "$1" = --user ] && [ "$2" = enable ]; then
  exit 1
fi
if [ "$1" = --user ] && [ "$2" = start ]; then : > "$DISKM_DEPLOY_TEST_ROOT/timer-active"; fi
SH
cat > "$fake/bin/uname" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "${FAKE_PLATFORM:-Linux}"
SH
cat > "$fake/bin/launchctl" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$DISKM_DEPLOY_TEST_ROOT/launchctl.log"
case "$1" in
  print)
    if [[ "$2" == */com.jleechanorg.disk-magician-scratch-index || "$2" == */com.jleechanorg.disk-magician-cleanup-health ]]; then
      [ "${FAKE_RETIRE_MAC_JOBS_ACTIVE:-0}" = 1 ]
    else
      [[ "$2" != */com.jleechanorg.disk-magician-session-prune ]] && [ "${FAKE_LAUNCHD_LOADED:-0}" = 1 ]
    fi
    ;;
  bootstrap)
    if [ "${FAIL_ACTIVATION:-0}" = 1 ] && [ ! -e "$DISKM_DEPLOY_TEST_ROOT/launchctl-failed-once" ]; then
      : > "$DISKM_DEPLOY_TEST_ROOT/launchctl-failed-once"
      exit 1
    fi
    ;;
  *) ;;
esac
SH
cat > "$fake/bin/codesign" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
if [ "${FAIL_CODESIGN:-0}" = 1 ]; then exit 1; fi
case "$1" in
  --force)
    shift
    while [ "$1" != --sign ]; do shift; done
    identity=$2
    shift 2
    while [ "$1" != --identifier ]; do shift; done
    identifier=$2
    file=${@: -1}
    requirement="${FAKE_CODESIGN_REQUIREMENT:-identifier \"$identifier\" and certificate leaf[subject.CN] = \"$identity\"}"
    printf '\n# FAKE-CODESIGN:%s\n' "$requirement" >> "$file"
    ;;
  --verify)
    file=${@: -1}
    grep -Fq '# FAKE-CODESIGN:' "$file"
    ;;
  -d)
    file=${@: -1}
    requirement=$(sed -n 's/^# FAKE-CODESIGN://p' "$file" | tail -1)
    [ -n "$requirement" ]
    printf 'designated => %s\n' "$requirement" >&2
    ;;
  *) exit 2 ;;
esac
SH
chmod +x "$fake/bin/"*
export PATH="$fake/bin:/usr/bin:/bin:/usr/sbin:/sbin"

deploy_native() {
  env -u DISKM_MANAGED_RUN scripts/deploy_native.sh --budget-bytes "$DISKM_DEPLOY_TEST_BUDGET_BYTES" "$@"
}

before_runs=$(grep -c '^start|' "$DISKM_RUN_LOG" || true)
if env -u DISKM_MANAGED_RUN scripts/deploy_native.sh; then
  printf '%s\n' 'deployment without a caller budget unexpectedly succeeded' >&2
  exit 1
fi
if env -u DISKM_MANAGED_RUN scripts/deploy_native.sh --budget-bytes 0; then
  printf '%s\n' 'deployment with a zero budget unexpectedly succeeded' >&2
  exit 1
fi
test "$(grep -c '^start|' "$DISKM_RUN_LOG" || true)" -eq "$before_runs"
if DISKM_MANAGED_RUN=1 scripts/deploy_native.sh --budget-bytes "$DISKM_DEPLOY_TEST_BUDGET_BYTES"; then
  printf '%s\n' 'nested deployment unexpectedly succeeded' >&2
  exit 1
fi
test "$(grep -c '^start|' "$DISKM_RUN_LOG" || true)" -eq "$before_runs"
grep -Fq 'deferred|nested_run|' "$DISKM_RUN_LOG"

ln -s /old/diskm "$HOME/.local/bin/diskm"
ln -s /old/magician "$HOME/.local/bin/disk-magician"
printf '%s\n' '{"source_sha":"old","binary_path":"/old/diskm","installed_version":"old","extra":"retained"}' > "$HOME/.disk_magician_state/deployed.json"
printf '%s\n' 'old unit' > "$HOME/.config/systemd/user/diskm-scratch-expired.timer"
for unit in diskm-scratch-index.timer diskm-scratch-index.service diskm-cleanup-health.timer diskm-cleanup-health.service; do
  printf 'legacy %s\n' "$unit" > "$HOME/.config/systemd/user/$unit"
done
export FAKE_RETIRE_UNITS_ACTIVE=1
export FAKE_RETIRE_UNITS_ENABLED=1

deploy_native
linux_root=$(awk -F '|' '$1 == "start" && $6 == "Linux" { print $7; exit }' "$DISKM_RUN_LOG")
test -n "$linux_root"
grep -Fq "start|$repo|deploy-native-build|build|$DISKM_DEPLOY_TEST_BUDGET_BYTES|Linux|$linux_root" "$DISKM_RUN_LOG"
python3 - "$linux_root.records.jsonl" "$HOME/.disk_magician_state/deployed.json" <<'RECORD'
import json, sys
record, deployed = [json.load(open(p)) for p in sys.argv[1:]]
assert record == {k: deployed[k] for k in ("source_sha","binary_sha256","deployed_at")}
RECORD
grep -Fq "finish|$linux_root|0" "$DISKM_RUN_LOG"
grep -Fq "$linux_root|1|$linux_root/target" "$fake/cargo.log"
for unit in diskm-scratch-index.timer diskm-scratch-index.service diskm-cleanup-health.timer diskm-cleanup-health.service; do
  test ! -e "$HOME/.config/systemd/user/$unit"
done
grep -Fq -- '--user disable --now diskm-scratch-index.timer' "$DISKM_DEPLOY_TEST_ROOT/systemctl.log"
grep -Fq -- '--user disable --now diskm-cleanup-health.timer' "$DISKM_DEPLOY_TEST_ROOT/systemctl.log"
grep -Fq -- '--user stop diskm-scratch-index.service' "$DISKM_DEPLOY_TEST_ROOT/systemctl.log"
grep -Fq -- '--user stop diskm-cleanup-health.service' "$DISKM_DEPLOY_TEST_ROOT/systemctl.log"
unset FAKE_RETIRE_UNITS_ACTIVE
unset FAKE_RETIRE_UNITS_ENABLED
test "$(readlink "$HOME/.local/bin/diskm")" = "$(readlink "$HOME/.local/bin/disk-magician")"
grep -q '"source_sha"' "$HOME/.disk_magician_state/deployed.json"
grep -q '"extra": "retained"' "$HOME/.disk_magician_state/deployed.json"
grep -q 'OnUnitActiveSec=60s' "$HOME/.config/systemd/user/diskm-scratch-expired.timer"
grep -Fq "Environment=DISK_MAGICIAN_CONFIG=$HOME/.config/disk-magician/config.json" "$HOME/.config/systemd/user/diskm-scratch-expired.service"
grep -Fq "Environment=DISK_MAGICIAN_STATE_DIR=$HOME/.disk_magician_state" "$HOME/.config/systemd/user/diskm-scratch-expired.service"
grep -Fq "Environment=\"DISK_MAGICIAN_STATE_DIR=$HOME/.disk_magician_state\"" "$HOME/.config/systemd/user/diskm-session-prune.service"
grep -Fq 'session-prune --clean' "$HOME/.config/systemd/user/diskm-session-prune.service"
grep -q 'OnBootSec=60s' "$HOME/.config/systemd/user/diskm-session-prune.timer"
grep -q 'OnUnitActiveSec=60s' "$HOME/.config/systemd/user/diskm-session-prune.timer"
grep -Fq 'worktree-archive --clean' "$HOME/.config/systemd/user/disk-magician-worktree-hygiene.service"
grep -Fq 'Environment=WORKTREE_APPROVED=1' "$HOME/.config/systemd/user/disk-magician-worktree-hygiene.service"
grep -Fq -- '--user enable --now diskm-session-prune.timer' "$DISKM_DEPLOY_TEST_ROOT/systemctl.log"
! grep -qE -- 'enable --now diskm-(scratch|temp)' "$DISKM_DEPLOY_TEST_ROOT/systemctl.log"

mkdir -p "$HOME/.config/disk-magician"
printf '{}\n' > "$HOME/.config/disk-magician/linux-scratch.json"
DISK_MAGICIAN_STATE_DIR="$fake/custom-state" deploy_native
grep -Fq "Environment=DISK_MAGICIAN_CONFIG=$HOME/.config/disk-magician/linux-scratch.json" "$HOME/.config/systemd/user/diskm-scratch-expired.service"
grep -Fq "Environment=DISK_MAGICIAN_STATE_DIR=$fake/custom-state" "$HOME/.config/systemd/user/diskm-scratch-expired.service"
grep -q '"source_sha"' "$fake/custom-state/deployed.json"
deploy_native
test "$(grep -Fc -- '--user enable --now diskm-session-prune.timer' "$DISKM_DEPLOY_TEST_ROOT/systemctl.log")" -eq 1

old_diskm=$(readlink "$HOME/.local/bin/diskm")
old_metadata=$(cat "$HOME/.disk_magician_state/deployed.json")
old_timer=$(cat "$HOME/.config/systemd/user/diskm-scratch-expired.timer")
export FAIL_BUILD=1
if deploy_native; then
  printf '%s\n' 'build failure unexpectedly succeeded' >&2
  exit 1
fi
unset FAIL_BUILD
test "$(readlink "$HOME/.local/bin/diskm")" = "$old_diskm"
test "$(cat "$HOME/.disk_magician_state/deployed.json")" = "$old_metadata"
export DISKM_DEPLOY_TEST_ROOT="$fake"
export FAIL_ACTIVATION=1
: > "$DISKM_DEPLOY_TEST_ROOT/timer-active"
for unit in diskm-scratch-index.timer diskm-scratch-index.service diskm-cleanup-health.timer diskm-cleanup-health.service; do
  printf 'rollback %s\n' "$unit" > "$HOME/.config/systemd/user/$unit"
done
export FAKE_RETIRE_UNITS_ACTIVE=1
export FAKE_RETIRE_UNITS_ENABLED=1
if deploy_native; then
  printf '%s\n' 'activation failure unexpectedly succeeded' >&2
  exit 1
fi
test "$(readlink "$HOME/.local/bin/diskm")" = "$old_diskm"
test "$(cat "$HOME/.disk_magician_state/deployed.json")" = "$old_metadata"
test "$(cat "$HOME/.config/systemd/user/diskm-scratch-expired.timer")" = "$old_timer"
test -f "$DISKM_DEPLOY_TEST_ROOT/timer-active"
for unit in diskm-scratch-index.timer diskm-scratch-index.service diskm-cleanup-health.timer diskm-cleanup-health.service; do
  test "$(cat "$HOME/.config/systemd/user/$unit")" = "rollback $unit"
  grep -Fq -- "--user start $unit" "$DISKM_DEPLOY_TEST_ROOT/systemctl.log"
done
grep -Fq -- '--user enable diskm-scratch-index.timer' "$DISKM_DEPLOY_TEST_ROOT/systemctl.log"
grep -Fq -- '--user enable diskm-cleanup-health.timer' "$DISKM_DEPLOY_TEST_ROOT/systemctl.log"
unset FAKE_RETIRE_UNITS_ACTIVE
unset FAKE_RETIRE_UNITS_ENABLED

rm -f "$HOME/.config/systemd/user/diskm-session-prune.timer" "$DISKM_DEPLOY_TEST_ROOT/timer-active"
export FAIL_ACTIVATION=0
export FAIL_FIRST_ENABLE=1
if deploy_native; then
  printf '%s\n' 'first-install timer enable failure unexpectedly succeeded' >&2
  exit 1
fi
unset FAIL_FIRST_ENABLE
test ! -e "$HOME/.config/systemd/user/diskm-session-prune.timer"
grep -Fq -- '--user disable --now diskm-session-prune.timer' "$DISKM_DEPLOY_TEST_ROOT/systemctl.log"
test "$(readlink "$HOME/.local/bin/diskm")" = "$old_diskm"
test "$(cat "$HOME/.disk_magician_state/deployed.json")" = "$old_metadata"

export FAIL_ACTIVATION=0
export FAKE_PLATFORM=Darwin
export FAKE_LAUNCHD_LOADED=1
export FAKE_RETIRE_MAC_JOBS_ACTIVE=1
export HOME="$fake/home-mac"
mkdir -p "$HOME/Scratch/runs" "$HOME/.local/bin" "$HOME/.disk_magician_state"
ln -s /old/diskm "$HOME/.local/bin/diskm"
ln -s /old/magician "$HOME/.local/bin/disk-magician"
printf '%s\n' '{"source_sha":"old","extra":"retained"}' > "$HOME/.disk_magician_state/deployed.json"
scratch_index_plist="$HOME/Library/LaunchAgents/com.jleechanorg.disk-magician-scratch-index.plist"
health_plist="$HOME/Library/LaunchAgents/com.jleechanorg.disk-magician-cleanup-health.plist"
mkdir -p "$(dirname "$scratch_index_plist")"
printf '%s\n' 'legacy scratch-index job' > "$scratch_index_plist"
printf '%s\n' 'legacy cleanup-health job' > "$health_plist"
old_scratch_index_plist=$(cat "$scratch_index_plist")
old_health_plist=$(cat "$health_plist")
export FAIL_ACTIVATION=1
if deploy_native; then
  printf '%s\n' 'failed first Mac activation unexpectedly succeeded' >&2
  exit 1
fi
unset FAIL_ACTIVATION
test "$(cat "$scratch_index_plist")" = "$old_scratch_index_plist"
test "$(cat "$health_plist")" = "$old_health_plist"
grep -Fq "bootout gui/$(id -u)/com.jleechanorg.disk-magician-scratch-index" "$DISKM_DEPLOY_TEST_ROOT/launchctl.log"
grep -Fq "bootout gui/$(id -u)/com.jleechanorg.disk-magician-cleanup-health" "$DISKM_DEPLOY_TEST_ROOT/launchctl.log"
grep -Fq "bootstrap gui/$(id -u) $scratch_index_plist" "$DISKM_DEPLOY_TEST_ROOT/launchctl.log"
grep -Fq "bootstrap gui/$(id -u) $health_plist" "$DISKM_DEPLOY_TEST_ROOT/launchctl.log"
rm -f "$DISKM_DEPLOY_TEST_ROOT/launchctl-failed-once"
deploy_native
unset FAKE_RETIRE_MAC_JOBS_ACTIVE
mac_root=$(awk -F '|' '$1 == "start" && $6 == "Darwin" { root = $7 } END { print root }' "$DISKM_RUN_LOG")
test -n "$mac_root"
grep -Fq "start|$repo|deploy-native-build|build|$DISKM_DEPLOY_TEST_BUDGET_BYTES|Darwin|$mac_root" "$DISKM_RUN_LOG"
grep -Fq "finish|$mac_root|0" "$DISKM_RUN_LOG"
grep -Fq "$mac_root|1|$mac_root/target" "$fake/cargo.log"
stable_diskm="$HOME/.local/bin/diskm"
test -f "$stable_diskm" && test ! -L "$stable_diskm"
test -L "$HOME/.local/bin/disk-magician"
test "$(readlink "$HOME/.local/bin/disk-magician")" = "$stable_diskm"
grep -Fq '# FAKE-CODESIGN:identifier "com.jleechanorg.disk-magician" and certificate leaf[subject.CN] = "Apple Development"' "$stable_diskm"
first_mac_hash=$(shasum -a 256 "$stable_diskm" | awk '{print $1}')
first_mac_requirement=$(sed -n 's/^# FAKE-CODESIGN://p' "$stable_diskm" | tail -1)
release_copy="$HOME/.local/libexec/diskm-native/$(git -C "$repo" rev-parse HEAD)/diskm-$first_mac_hash"
test -x "$release_copy"
test ! -e "$scratch_index_plist"
test ! -e "$health_plist"
snapshot_plist="$HOME/Library/LaunchAgents/com.jleechanorg.disk-magician-snapshot.plist"
grep -Fq "<string>$stable_diskm</string>" "$snapshot_plist"
for plist in "$HOME"/Library/LaunchAgents/com.jleechanorg.disk-magician-*.plist; do
  if ! grep -Fq "<string>$stable_diskm</string>" "$plist"; then
    grep -Fq '"$HOME/.local/bin/diskm"' "$plist"
  fi
done
deploy_native
test "$(shasum -a 256 "$stable_diskm" | awk '{print $1}')" = "$first_mac_hash"
test "$(sed -n 's/^# FAKE-CODESIGN://p' "$stable_diskm" | tail -1)" = "$first_mac_requirement"
test "$(cat "$HOME/.disk_magician_state/deployed.json" | python3 -c 'import json,sys; print(json.load(sys.stdin)["previous_binary_path"])')" = "$release_copy"
old_diskm_hash=$(shasum -a 256 "$stable_diskm" | awk '{print $1}')
old_metadata=$(cat "$HOME/.disk_magician_state/deployed.json")
export FAKE_CODESIGN_REQUIREMENT='identifier "different"'
if deploy_native; then
  printf '%s\n' 'changed Mac designated requirement unexpectedly succeeded' >&2
  exit 1
fi
unset FAKE_CODESIGN_REQUIREMENT
test "$(shasum -a 256 "$stable_diskm" | awk '{print $1}')" = "$old_diskm_hash"
test "$(cat "$HOME/.disk_magician_state/deployed.json")" = "$old_metadata"
export FAIL_CODESIGN=1
if deploy_native; then
  printf '%s\n' 'signing failure unexpectedly succeeded' >&2
  exit 1
fi
unset FAIL_CODESIGN
test "$(shasum -a 256 "$stable_diskm" | awk '{print $1}')" = "$old_diskm_hash"
test "$(cat "$HOME/.disk_magician_state/deployed.json")" = "$old_metadata"
export DISKM_CODESIGN_IDENTITY=-
if deploy_native; then
  printf '%s\n' 'ad-hoc Mac signing identity unexpectedly succeeded' >&2
  exit 1
fi
unset DISKM_CODESIGN_IDENTITY
test "$(shasum -a 256 "$HOME/.local/libexec/diskm-native/$(git -C "$repo" rev-parse HEAD)/diskm-$first_mac_hash" | awk '{print $1}')" = "$first_mac_hash"
grep -q 'bootstrap gui/' "$DISKM_DEPLOY_TEST_ROOT/launchctl.log"
session_plist="$HOME/Library/LaunchAgents/com.jleechanorg.disk-magician-session-prune.plist"
grep -Fq "bootstrap gui/$(id -u) $session_plist" "$DISKM_DEPLOY_TEST_ROOT/launchctl.log"
grep -Fq '<string>session-prune</string>' "$session_plist"
rotate_plist="$HOME/Library/LaunchAgents/com.jleechanorg.disk-magician-log-rotate.plist"
test ! -e "$health_plist"
grep -Fq '<string>rotate-logs</string>' "$rotate_plist"
grep -Fq "bootstrap gui/$(id -u) $rotate_plist" "$DISKM_DEPLOY_TEST_ROOT/launchctl.log"
hygiene_plist="$HOME/Library/LaunchAgents/com.jleechanorg.disk-magician-worktree-hygiene.plist"
python3 - "$hygiene_plist" "$HOME" <<'PLIST'
import plistlib, sys
home = sys.argv[2]
with open(sys.argv[1],"rb") as f:
    args = plistlib.load(f)["ProgramArguments"]
assert args == [home+"/.local/bin/diskm","worktree-archive","--clean","--root",home+"/.worktrees","--root",home+"/scratch"], args
PLIST
old_plist=$(cat "$HOME/Library/LaunchAgents/com.jleechanorg.disk-magician-snapshot.plist")
old_diskm_hash=$(shasum -a 256 "$HOME/.local/bin/diskm" | awk '{print $1}')
old_metadata=$(cat "$HOME/.disk_magician_state/deployed.json")
export FAIL_ACTIVATION=1
if deploy_native; then
  printf '%s\n' 'launchd activation failure unexpectedly succeeded' >&2
  exit 1
fi
test "$(shasum -a 256 "$HOME/.local/bin/diskm" | awk '{print $1}')" = "$old_diskm_hash"
test "$(cat "$HOME/.disk_magician_state/deployed.json")" = "$old_metadata"
test "$(cat "$HOME/Library/LaunchAgents/com.jleechanorg.disk-magician-snapshot.plist")" = "$old_plist"
printf '%s\n' 'deployment success, repeat, and failed-activation rollback passed'
