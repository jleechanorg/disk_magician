#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf '%s\n' 'Usage: scripts/deploy_native.sh --budget-bytes BYTES [--check]'
}

mode=apply
budget_bytes=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --budget-bytes)
      [ "$#" -ge 2 ] || { usage >&2; exit 2; }
      budget_bytes=$2
      shift 2
      ;;
    --check)
      mode=check
      shift
      ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done

repo=$(cd "$(dirname "$0")/.." && pwd -P)
home=$(cd "$HOME" && pwd -P)
platform=$(uname -s)
case "$platform" in Darwin|Linux) ;; *) printf 'unsupported platform: %s\n' "$platform" >&2; exit 2 ;; esac

if [ "${DISKM_DEPLOY_INNER:-0}" != 1 ]; then
  case "$budget_bytes" in
    ''|*[!0-9]*) usage >&2; printf '%s\n' 'a positive --budget-bytes value is required' >&2; exit 2 ;;
  esac
  case "$budget_bytes" in *[1-9]*) ;; *) printf '%s\n' 'a positive --budget-bytes value is required' >&2; exit 2 ;; esac
  export DISKM_DEPLOY_INNER=1
  run_args=(--budget-bytes "$budget_bytes")
  if [ "$mode" = check ]; then run_args+=(--check); fi
  exec diskm run --repo "$repo" --purpose deploy-native-build --kind build \
    --budget-bytes "$budget_bytes" -- "$repo/scripts/deploy_native.sh" "${run_args[@]}"
fi

if [ "${DISKM_MANAGED_RUN:-}" != 1 ] || [ -z "${OUTPUT_ROOT:-}" ]; then
  printf '%s\n' 'deployment build must run inside its managed diskm run lease' >&2
  exit 75
fi
build_root=$OUTPUT_ROOT
export CARGO_TARGET_DIR="$build_root/target"
backups=()
committed=0
touched_jobs=()
loaded_jobs=()
enabled_jobs=()
bin_dir="$home/.local/bin"
signed_candidate=""
retire_launch_agent() {
  local label=$1 plist="$home/Library/LaunchAgents/$1.plist"
  if [ ! -e "$plist" ] && [ ! -L "$plist" ]; then return 0; fi
  snapshot "$plist"
  if launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; then
    touched_jobs+=("$label")
    loaded_jobs+=("$label")
    launchctl bootout "gui/$(id -u)/$label"
  fi
  rm -f "$plist"
}
snapshot() {
  local target=$1 backup="$1.rollback.$$"
  if [ -e "$target" ] || [ -L "$target" ]; then
    cp -a "$target" "$backup"
  else
    backup="$target.rollback.$$.absent"
    : > "$backup"
  fi
  backups+=("$backup")
}
rollback() {
  local backup target
  if [ "$platform" = Linux ] && [ "${first_session_timer:-false}" = true ]; then
    systemctl --user disable --now diskm-session-prune.timer >/dev/null 2>&1 || true
  fi
  for backup in ${backups[@]+"${backups[@]}"}; do
    if [[ "$backup" == *.absent ]]; then
      target=${backup%.rollback.$$.absent}
      rm -f "$target" "$backup"
    else
      target=${backup%.rollback.$$}
      mv -f "$backup" "$target"
    fi
  done
  if [ "$platform" = Linux ]; then
    systemctl --user daemon-reload || true
    for job in ${enabled_jobs[@]+"${enabled_jobs[@]}"}; do
      systemctl --user enable "$job" >/dev/null 2>&1 || true
    done
    for job in ${loaded_jobs[@]+"${loaded_jobs[@]}"}; do
      systemctl --user start "$job" >/dev/null 2>&1 || true
    done
  else
    for label in ${touched_jobs[@]+"${touched_jobs[@]}"}; do
      plist="$home/Library/LaunchAgents/$label.plist"
      launchctl bootout "gui/$(id -u)/$label" >/dev/null 2>&1 || true
      if [[ " ${loaded_jobs[*]-} " == *" $label "* ]]; then
        launchctl bootstrap "gui/$(id -u)" "$plist" >/dev/null 2>&1 || true
      fi
    done
  fi
}
finish() {
  local status=$?
  if [ "$status" -ne 0 ] && [ "$committed" -eq 0 ] && [ -n "${backups[0]-}" ]; then rollback; fi
  for backup in ${backups[@]+"${backups[@]}"}; do rm -f "$backup"; done
  if [ -n "$signed_candidate" ]; then rm -f "$signed_candidate" "$bin_dir/.diskm.stable.$$"; fi
  exit "$status"
}
trap finish EXIT
cargo build --release --locked --manifest-path "$repo/rust/Cargo.toml"
candidate="$CARGO_TARGET_DIR/release/diskm"
test -x "$candidate"
sha=$(git -C "$repo" rev-parse HEAD)
version=$(awk -F '"' '/^version = / {print $2; exit}' "$repo/rust/Cargo.toml")
test -n "$version"
if [ "$mode" = apply ] && ! git -C "$repo" diff-index --quiet HEAD --; then
  printf '%s\n' 'refusing deployment from a checkout with modified tracked source' >&2
  exit 75
fi
binary_hash=$(shasum -a 256 "$candidate" | awk '{print $1}')
# An older folder-only binary must not silently replace individual output expiry.
"$candidate" --help | grep -F -- '--outputs' >/dev/null
"$candidate" time-windows >/dev/null
if [ "$mode" = check ]; then
  printf 'candidate_sha=%s\nversion=%s\nbinary_sha256=%s\nplatform=%s\n' "$sha" "$version" "$binary_hash" "$platform"
  exit 0
fi

libexec="$home/.local/libexec/diskm-native/$sha"
mkdir -p "$libexec" "$bin_dir"
metadata_dir="${DISK_MAGICIAN_STATE_DIR:-$home/.disk_magician_state}"
mkdir -p "$metadata_dir"
stable_diskm="$bin_dir/diskm"
release_binary="$libexec/diskm"
if [ "$platform" = Darwin ]; then
  signing_identity="${DISKM_CODESIGN_IDENTITY:-Apple Development}"
  if [ "$signing_identity" = "-" ]; then
    printf '%s\n' 'ad-hoc signing is not permitted for the stable Mac executable' >&2
    exit 78
  fi
  signed_candidate="$CARGO_TARGET_DIR/release/diskm.signed.$$"
  cp "$candidate" "$signed_candidate"
  codesign --force --timestamp=none --sign "$signing_identity" --identifier com.jleechanorg.disk-magician "$signed_candidate"
  codesign --verify --strict "$signed_candidate"
  new_requirement=$(codesign -d -r- "$signed_candidate" 2>&1 | sed -n 's/^designated => //p')
  [ -n "$new_requirement" ] || { printf '%s\n' 'signed Mac executable has no designated requirement' >&2; exit 78; }
  if [ -f "$stable_diskm" ] && [ ! -L "$stable_diskm" ] && codesign --verify --strict "$stable_diskm" >/dev/null 2>&1; then
    old_requirement=$(codesign -d -r- "$stable_diskm" 2>&1 | sed -n 's/^designated => //p')
    [ "$old_requirement" = "$new_requirement" ] || { printf '%s\n' 'Mac signing identity changed; refusing to replace the stable TCC executable' >&2; exit 78; }
  fi
  binary_hash=$(shasum -a 256 "$signed_candidate" | awk '{print $1}')
  release_binary="$libexec/diskm-$binary_hash"
fi
snapshot "$bin_dir/diskm"
snapshot "$bin_dir/disk-magician"
snapshot "$metadata_dir/deployed.json"
if [ ! -e "$release_binary" ]; then
  install -m 0755 "${signed_candidate:-$candidate}" "$release_binary.tmp.$$"
  mv "$release_binary.tmp.$$" "$release_binary"
fi
test "$(shasum -a 256 "$release_binary" | awk '{print $1}')" = "$binary_hash"
"$release_binary" --help >/dev/null

if [ "$platform" = Darwin ]; then
  stable_candidate="$bin_dir/.diskm.stable.$$"
  install -m 0755 "$release_binary" "$stable_candidate"
  codesign --verify --strict "$stable_candidate"
  test "$(codesign -d -r- "$stable_candidate" 2>&1 | sed -n 's/^designated => //p')" = "$new_requirement"
  mv -f "$stable_candidate" "$stable_diskm"
  ln -s "$stable_diskm" "$bin_dir/disk-magician.tmp.$$"
  mv -f "$bin_dir/disk-magician.tmp.$$" "$bin_dir/disk-magician"
else
  for alias in diskm disk-magician; do
    ln -s "$libexec/diskm" "$bin_dir/$alias.tmp.$$"
    mv -f "$bin_dir/$alias.tmp.$$" "$bin_dir/$alias"
  done
fi

if [ "$platform" = Linux ]; then
  unit_dir="$home/.config/systemd/user"
  mkdir -p "$unit_dir"
  if [ -f "$home/.config/disk-magician/linux-scratch.json" ]; then
    linux_config="$home/.config/disk-magician/linux-scratch.json"
  else
    linux_config="$home/.config/disk-magician/config.json"
  fi
  first_session_timer=false
  if [ ! -e "$unit_dir/diskm-session-prune.timer" ]; then first_session_timer=true; fi
  retired_units=(diskm-scratch-index.timer diskm-scratch-index.service diskm-cleanup-health.timer diskm-cleanup-health.service)
  for unit in "${retired_units[@]}"; do
    unit_path="$unit_dir/$unit"
    if [ -e "$unit_path" ] || [ -L "$unit_path" ]; then snapshot "$unit_path"; fi
  done
  for timer in diskm-scratch-index.timer diskm-cleanup-health.timer; do
    if [ -e "$unit_dir/$timer" ] || [ -L "$unit_dir/$timer" ]; then
      if systemctl --user is-active --quiet "$timer"; then loaded_jobs+=("$timer"); fi
      if systemctl --user is-enabled --quiet "$timer"; then enabled_jobs+=("$timer"); fi
      systemctl --user disable --now "$timer"
    fi
  done
  for service in diskm-scratch-index.service diskm-cleanup-health.service; do
    if [ -e "$unit_dir/$service" ] || [ -L "$unit_dir/$service" ]; then
      if systemctl --user is-active --quiet "$service"; then loaded_jobs+=("$service"); fi
      systemctl --user stop "$service"
    fi
  done
  for unit in "${retired_units[@]}"; do rm -f "$unit_dir/$unit"; done
  for unit in diskm-scratch-expired.service diskm-scratch-expired.timer diskm-scratch-reclaim.service diskm-scratch-reclaim.timer diskm-temp-clean.service diskm-temp-clean.timer diskm-session-prune.service diskm-session-prune.timer disk-magician-worktree-hygiene.service disk-magician-worktree-hygiene.timer; do
    template="$repo/systemd/$unit.in"
    [ -f "$template" ] || continue
    snapshot "$unit_dir/$unit"
    case "$unit" in *.timer)
      if systemctl --user is-active --quiet "$unit"; then loaded_jobs+=("$unit"); fi ;;
    esac
    python3 "$repo/scripts/render_template.py" "$template" "$unit_dir/$unit" --diskm "$libexec/diskm" \
      --set CONFIG_PATH="$linux_config" \
      --set STATE_PATH="$metadata_dir" \
      --set ROOT_PATH=/ \
      --set DELETION_LOG="$home/.local/state/disk-magician/deletions.log"
  done
  systemctl --user daemon-reload
  for timer in diskm-scratch-expired.timer diskm-scratch-reclaim.timer diskm-temp-clean.timer diskm-session-prune.timer disk-magician-worktree-hygiene.timer; do
    if [[ " ${loaded_jobs[*]-} " == *" $timer "* ]]; then
      systemctl --user try-restart "$timer"
    elif [ "$timer" = diskm-session-prune.timer ] && [ "$first_session_timer" = true ]; then
      systemctl --user enable --now "$timer"
    fi
  done
else
  agent_dir="$home/Library/LaunchAgents"
  mkdir -p "$agent_dir"
  retire_launch_agent com.jleechanorg.disk-magician-scratch-index
  retire_launch_agent com.jleechanorg.disk-magician-cleanup-health
  for job in snapshot scratch-pressure scratch-expired tmp-scratch evidence-holds state-commit session-prune log-rotate worktree-hygiene git-packs; do
    label="com.jleechanorg.disk-magician-$job"
    extra=(--diskm "$stable_diskm")
    if [ "$job" = state-commit ] && [ "${DISK_MAGICIAN_DEPLOY_STATE_COMMIT:-0}" != 1 ] && [ ! -f "$agent_dir/$label.plist" ]; then
      continue
    fi
    if [ "$job" = git-packs ]; then
      [ -f "$agent_dir/$label.plist" ] || continue
      pack_repo=$(python3 -c 'import plistlib,sys; a=plistlib.load(open(sys.argv[1],"rb"))["ProgramArguments"];print(a[a.index("--repo")+1])' "$agent_dir/$label.plist")
      mkdir -p "$libexec/scripts"
      install -m 0755 "$repo/scripts/git_pack_maintenance.py" "$libexec/scripts/git_pack_maintenance.py"
      extra+=(--set "REPO=$libexec" --set "GIT_REPO=$pack_repo")
    fi
    template="$repo/launchd/$label.plist.template"
    [ -f "$template" ] || continue
    first_auto_install=false
    if { [ "$job" = session-prune ] || [ "$job" = log-rotate ]; } && [ ! -e "$agent_dir/$label.plist" ]; then first_auto_install=true; fi
    snapshot "$agent_dir/$label.plist"
    touched_jobs+=("$label")
    if launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; then loaded_jobs+=("$label"); fi
    python3 "$repo/scripts/render_template.py" "$template" "$agent_dir/$label.plist" "${extra[@]}"
    if [[ " ${loaded_jobs[*]-} " == *" $label "* ]]; then
      launchctl bootout "gui/$(id -u)/$label"
      launchctl bootstrap "gui/$(id -u)" "$agent_dir/$label.plist"
    elif [ "$first_auto_install" = true ]; then
      launchctl bootstrap "gui/$(id -u)" "$agent_dir/$label.plist"
    fi
  done
fi

if [ "$platform" = Linux ]; then
  "$bin_dir/diskm" --help >/dev/null
else
  codesign --verify --strict "$stable_diskm"
fi
"$bin_dir/disk-magician" --help >/dev/null
deployed_binary="$libexec/diskm"
if [ "$platform" = Darwin ]; then deployed_binary="$stable_diskm"; fi
python3 - "$metadata_dir/deployed.json.tmp.$$" "$metadata_dir/deployed.json" "$deployed_binary" "$version" "$sha" "$binary_hash" "$platform" "$home/.local/libexec/diskm-native" <<'PY'
import datetime, json, os, sys
temporary, destination, binary_path, version, revision, digest, platform, native_root = sys.argv[1:]
value = {}
try:
    with open(destination, encoding="utf-8") as stream:
        value = json.load(stream)
        if not isinstance(value, dict):
            value = {}
except (OSError, ValueError):
    pass
previous_path = value.get("binary_path")
previous_version = value.get("installed_version")
previous_revision = value.get("source_sha", value.get("revision"))
if platform == "Darwin" and previous_revision:
    previous_digest = value.get("binary_sha256")
    previous_dir = os.path.join(native_root, previous_revision)
    immutable_previous = os.path.join(previous_dir, "diskm-" + previous_digest) if previous_digest else ""
    if not os.path.isfile(immutable_previous):
        immutable_previous = os.path.join(previous_dir, "diskm")
    if os.path.isfile(immutable_previous):
        previous_path = immutable_previous
value.update({
    "binary_path": binary_path,
    "binary_sha256": digest,
    "deployed_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
    "installed_version": version,
    "previous_binary_path": previous_path,
    "previous_installed_version": previous_version,
    "previous_source_sha": previous_revision,
    "runtime": "rust",
    "source_sha": revision,
})
with open(temporary, "w", encoding="utf-8") as stream:
    json.dump(value, stream, sort_keys=True)
    stream.write("\n")
# The launcher's separate protected record survives whole-build cleanup.
record = os.environ["DISKM_RECORD_FILE"]
if record != os.environ["OUTPUT_ROOT"] + ".records.jsonl":
    raise ValueError("unexpected managed record destination")
with os.fdopen(os.open(record, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as stream:
    print(json.dumps({k: value[k] for k in ("source_sha", "binary_sha256", "deployed_at")}), file=stream)
os.replace(temporary, destination)
PY
committed=1
printf 'deployed revision=%s binary_sha256=%s platform=%s\n' "$sha" "$binary_hash" "$platform"
