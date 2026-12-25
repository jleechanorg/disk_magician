#!/bin/bash
# One-off delete under live DELETION APPROVED (2026-12-16 22:2x PT) for >12h files.
# Exact literal targets only. Records canonical TSV deletion lines.
set -u
TS="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
LOG="$HOME/Library/Logs/disk-magician-deletions.log"
rm_tree2() {
  local p="$1"
  [ -e "$p" ] || { echo "GONE $p"; return 0; }
  chflags -R nouchg "$p" 2>/dev/null || true
  local sz; sz=$(du -sk "$p" 2>/dev/null | cut -f1); sz=${sz:-0}
  rm -rf -- "$p" 2>/dev/null
  if [ -e "$p" ]; then echo "FAIL $p"; return 1; fi
  printf '%s\toneoff-deletes\tremove\t%s\t%s\t%s\n' "$TS" "DELETION_APPROVED-2026-12-16T22:21PT" "$p" "$((sz*1024))" >> "$LOG"
  echo "DELETED $((sz)) KiB $p"
}
