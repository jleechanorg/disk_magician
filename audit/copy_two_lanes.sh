#!/bin/bash
# Two throttled rclone lanes moving remaining Camera Uploads >1y files to GCS ARCHIVE.
# COPY ONLY — never deletes from Dropbox.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
CFG="/tmp/rclone-merged.conf"
for i in 0 1; do
  nohup rclone --config "$CFG" copy dropbox:"Camera Uploads" \
    "gcs:worldarchitecture-ai-camera-archive-20261216/Camera Uploads" \
    --files-from "/tmp/cam_lane$i.txt" --transfers 2 --checkers 2 --tpslimit 2 --tpslimit-burst 2 \
    --retries 12 --low-level-retries 12 --timeout 120s --contimeout 30s \
    --log-file "/tmp/rclone_cam_lane$i.log" --log-level INFO --stats 120s \
    > "/tmp/rclone_cam_lane$i.out" 2>&1 &
  echo "lane $i pid $!"
done
