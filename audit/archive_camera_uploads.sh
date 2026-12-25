#!/bin/bash
# Resume/continue: move Dropbox "Camera Uploads" files older than 1 year (by ModTime < 2025-12-16)
# to GCS Archive bucket gs://worldarchitecture-ai-camera-archive-20261216/Camera Uploads/.
# 1) Recomputes missing files from cam_list.json (Dropbox list captured 2026-12-16).
# 2) Runs rclone copy with rate limits (Dropbox throttles aggressive listing).
# Requires: rclone config with [dropbox] (existing ~/.config/rclone/rclone.conf) + [gcs] env_auth
#           (gcloud auth application-default; project worldarchitecture-ai).
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
BUCKET="gs://worldarchitecture-ai-camera-archive-20261216/Camera Uploads"
CFG="${RCLONE_CONFIG:-$HOME/.config/rclone/rclone.conf}"
# ensure gcs remote exists in config
if ! grep -q '^\[gcs\]' "$CFG" 2>/dev/null; then
  cat >> "$CFG" <<'EOF'

[gcs]
type = google cloud storage
env_auth = true
project_number = 754683067800
location = us-west1
storage_class = ARCHIVE
bucket_policy_only = true
EOF
fi
python3 "$HERE/cam_verify.py" || true
# cam_verify writes cam_missing.txt (old files not yet in bucket by name)
if [ -s "$HERE/cam_missing.txt" ]; then
  rclone --config "$CFG" copy dropbox:"Camera Uploads" "gcs:worldarchitecture-ai-camera-archive-20261216/Camera Uploads" \
    --files-from "$HERE/cam_missing.txt" --transfers 4 --checkers 4 --tpslimit 4 --tpslimit-burst 4 \
    --retries 12 --low-level-retries 12 --timeout 120s --contimeout 30s \
    --log-file /tmp/rclone_cam_go.log --log-level INFO --stats 120s
fi
