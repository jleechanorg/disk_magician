---
name: disk-report
description: Build a read-only file and directory report reconciled to live filesystem capacity.
---

# Disk report

Follow the [direct measurement procedure](../disk-root-cause/SKILL.md).
Run independent roots concurrently within host resource limits. Never
require a snapshot, a cleaner or a candidate list to start measuring.

## Collect

Record start and finish times, host, mount identity and `df -kP` capacity,
used and available KiB for every local filesystem in scope. Show the shared
space relationship on APFS. Count a loop image once on its backing filesystem
and show its mounted contents separately. Exclude remote mounts by default.
Document every exclusion, error, missing permission and deadline.

Record path, file type, device, inode, link count, allocated blocks, apparent
bytes and mtime. Use `lstat` and stop at links and mount boundaries. Count
each hard-linked inode once per filesystem. Mark externally linked data and
shared APFS extents. When private bytes cannot be measured, report them as
unknown. Do not estimate potential free space from apparent size.

## Reconcile

Expand every directory over 5 GiB to its immediate children recursively.
Apply the finer repository inventory threshold to supporting measurements.
A large single file is a leaf. Drill down opaque directories in bounded
parallel passes. Report remaining opaque paths and measured lower bounds.

Reconcile each parent to its non-overlapping children including direct files.
Show measured bytes plus unexplained residual against filesystem usage.
Show free, reserved or shared capacity separately. Keep gaps visible even if
negative. Never silently adjust buckets to balance. Compare historical buckets
only across compatible complete samples and label current measurements separately.

## Decide what the numbers mean

Use the [entity and age rules](../../AGENTS.md#two-layers-for-operator-directed-cleanup).
Show old-file bytes within each build or worktree only as a diagnostic.
A single fresh dependency, dirty checkout or active holder can keep the whole
unit. Show independently disposable media separately, grouped by producer
and age. Distinguish idle candidates, holds, unknown ownership, unsupported
paths and verified removals. Include the largest files and the evidence
that could change each decision.

This report is read-only. Do not execute cleanup, change a schedule or
automatically publish a report. Follow the caller's reporting instructions.
