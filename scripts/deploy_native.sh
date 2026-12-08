#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf '%s\n' 'Usage: scripts/deploy_native.sh [--check]'
}

mode=apply
case "${1:-}" in
  "") ;;
  --check) mode=check ;;
  -h|--help) usage; exit 0 ;;
  *) usage >&2; exit 2 ;;
esac

repo=$(cd "$(dirname "$0")/.." && pwd -P)
home=$(cd "$HOME" && pwd -P)
platform=$(uname -s)
case "$platform" in Darwin|Linux) ;; *) printf 'unsupported platform: %s\n' "$platform" >&2; exit 2 ;; esac

build_root=$(diskm scratch-new "$repo" deploy-native-build --kind build)
case "$build_root" in "$home"/Scratch/runs/*|/Volumes/diskm-scratch/runs/*) ;; *) printf 'unregistered build path: %s\n' "$build_root" >&2; exit 75 ;; esac
export CARGO_TARGET_DIR="$build_root/target"
backups=()
committed=0
touched_jobs=()
loaded_jobs=()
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
  diskm scratch-finish "$build_root" "$([ "$status" -eq 0 ] && echo completed || echo abandoned)" >/dev/null 2>&1 || true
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
"$candidate" --help >/dev/null
"$candidate" time-windows >/dev/null
if [ "$mode" = check ]; then
  printf 'candidate_sha=%s\nversion=%s\nbinary_sha256=%s\nplatform=%s\n' "$sha" "$version" "$binary_hash" "$platform"
  exit 0
fi

libexec="$home/.local/libexec/diskm-native/$sha"
bin_dir="$home/.local/bin"
mkdir -p "$libexec" "$bin_dir"
metadata_dir="${DISK_MAGICIAN_STATE_DIR:-$home/.disk_magician_state}"
mkdir -p "$metadata_dir"
snapshot "$bin_dir/diskm"
snapshot "$bin_dir/disk-magician"
snapshot "$metadata_dir/deployed.json"
if [ ! -e "$libexec/diskm" ]; then
  install -m 0755 "$candidate" "$libexec/diskm.tmp.$$"
  mv "$libexec/diskm.tmp.$$" "$libexec/diskm"
fi
test "$(shasum -a 256 "$libexec/diskm" | awk '{print $1}')" = "$binary_hash"
"$libexec/diskm" --help >/dev/null

for alias in diskm disk-magician; do
  ln -s "$libexec/diskm" "$bin_dir/$alias.tmp.$$"
  mv -f "$bin_dir/$alias.tmp.$$" "$bin_dir/$alias"
done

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
  for job in snapshot scratch-pressure scratch-expired tmp-scratch evidence-holds state-commit home-godot-cache session-prune worktree-hygiene; do
    if [ "$job" = state-commit ] && [ "${DISK_MAGICIAN_DEPLOY_STATE_COMMIT:-0}" != 1 ]; then
      continue
    fi
    label="com.jleechanorg.disk-magician-$job"
    template="$repo/launchd/$label.plist.template"
    [ -f "$template" ] || continue
    first_auto_install=false
    if { [ "$job" = home-godot-cache ] || [ "$job" = session-prune ]; } && [ ! -e "$agent_dir/$label.plist" ]; then first_auto_install=true; fi
    snapshot "$agent_dir/$label.plist"
    touched_jobs+=("$label")
    if launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; then loaded_jobs+=("$label"); fi
    python3 "$repo/scripts/render_template.py" "$template" "$agent_dir/$label.plist" --diskm "$libexec/diskm"
    if [[ " ${loaded_jobs[*]-} " == *" $label "* ]]; then
      launchctl bootout "gui/$(id -u)/$label"
      launchctl bootstrap "gui/$(id -u)" "$agent_dir/$label.plist"
    elif [ "$first_auto_install" = true ]; then
      launchctl bootstrap "gui/$(id -u)" "$agent_dir/$label.plist"
    fi
  done
fi

"$bin_dir/diskm" --help >/dev/null
"$bin_dir/disk-magician" --help >/dev/null
python3 - "$metadata_dir/deployed.json.tmp.$$" "$metadata_dir/deployed.json" "$libexec/diskm" "$version" "$sha" "$binary_hash" "$platform" <<'PY'
import datetime, json, os, sys
temporary, destination, binary_path, version, revision, digest, platform = sys.argv[1:]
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
os.replace(temporary, destination)
PY
committed=1
printf 'deployed revision=%s binary_sha256=%s platform=%s\n' "$sha" "$binary_hash" "$platform"
