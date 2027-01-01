---
name: disk-root-cause
description: Explain current disk pressure, direct directory and file use, growth, and safe reclaim candidates.
---

# Disk root cause

Start with live measurements on every requested host. This procedure is read-only.
Continue if the CLI or history is unavailable.

## Measure the whole host

1. Save host, timestamp, raw `df -kP` and `mount` output before and after the walk.
   Record device, mountpoint, total, used and available KiB. Divide KiB by
   1,048,576 for GiB. Use `diskutil apfs list` on Mac and `findmnt` and
   `losetup -l` on Linux to identify shared storage.
2. Walk disjoint local mounts including Data, home, temporary storage, Scratch,
   worktrees, hidden and unregistered paths. Use [verified inventory](../../README.md#command-support)
   or bounded native walks. Start with `du -kx -d 1 "$root"` and inspect individual
   entries with `find "$root" -xdev` and lstat. Treat pathnames as data.
   Expand every real directory ≥100 MiB, including equality. Include direct
   files and smaller siblings in totals. Keep symlinks as leaves. Use
   `inventory --files` for a full file listing when supported.
3. Record path, device, inode, link count, type, apparent bytes, allocated
   blocks and mtime. Count allocated bytes once per device and inode across
   the walk. Keep the same accounting across resumed slices. Shared APFS
   extents can inflate totals. Report private bytes as unknown unless measured.
   Never add shared free space twice, a loop volume to its backing image,
   a mounted image to its source, or a parent to its children.
4. Preserve errors, exit status and unfinished paths. Queue mount boundaries
   separately. If one subtree stalls, continue its siblings and retry that
   subtree within the available budget. Mark coverage partial for gaps, timeouts,
   samples or caps. Distinguish rows displayed from rows inspected. Report
   omitted classes and deferred verdicts. Never assign zero to a missing row.
5. Reconcile disjoint allocations to used space on each mount. Show the signed
   residual, including negative values. Explain known sharing, open deleted
   files, snapshots and concurrent writes only where supported by evidence.
   A residual is not reclaimable space.

## Compare seven days

Read the owning host's [state repository](../../docs/operator-playbook.md#machine-specific-state-repo--where-the-ledger-lives-read-this-first-in-any-disk-investigation).
Inspect Git history for `snapshots/disk_snapshot.json` plus the live sample.
Filter by capture time within the last seven days, host, filesystem identity,
mountpoint and compatible capacity. Deduplicate repeated captures. Exclude
system-root readings from Mac Data even if total capacity matches.

Report sample count, actual time span, gaps and timestamps of both minima.
Use the lowest observed used KiB as the usage floor. Subtract that value
from current used KiB. Separately report minimum available KiB, current
available GiB and the gap to the requested target. Label sparse windows and
missing history. Never infer a floor from a directory inventory.

For directory changes compare only matching paths, boundaries and accounting
methods at two known times. Use recent file changes, open handles (`lsof`),
scheduler receipts and producer logs to test likely causes. Separate measured
growth from inferred attribution. Current size alone cannot explain a change.

## Report and hand off

Give the largest files and directories, exact paths, age, provenance, writers,
holds and unverified areas. Separate older bytes within a unit from whole units
eligible under [AGENTS.md](../../AGENTS.md). For authorized cleanup follow
[the cleanup checklist](../../.agents/skills/diskm/SKILL.md). Report net change
from fresh capacity readings separately from logged deletion sizes.
