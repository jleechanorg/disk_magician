---
name: diskm-emergency
description: Run emergency cleanup on Mac and jeff-ubuntu while other work continues.
---

# Emergency disk cleanup

Follow the two-layer policy in [AGENTS.md](../../../AGENTS.md). This skill
supplies the emergency workflow; it does not change timer behavior or cleaner
capabilities. Check installed binaries and receipts before claiming automation.

Keep the caller's main work running. Qualify independent hosts concurrently
when CPU, memory, disk and cleaner locks allow it. Keep one cleaner per host at
a time. Never install timers or change the retention floor here.

| Host | Temp root | Registered Scratch |
| --- | --- | --- |
| Mac | `/private/tmp` | `/Volumes/diskm-scratch` |
| jeff-ubuntu | `/tmp` | `/home/jleechan/Scratch` |

## Set the target

Use the explicit percentage, then DISKM_EMERGENCY_FREE_PCT, then 25.
Reject non-integers and values outside 1–99. Test each root independently
using available KiB × 100 ≥ capacity KiB × target percent. Do not stop
both roots when only one is healthy. Exclude the Mac user temp directory.
Keep active work running. Use existing inbox replies and do not rebroadcast.

## Read the live state

Read `diskm time-windows`, `df -kP`, machine snapshots, recent receipts and
deletion logs. Confirm mount identity with `diskm scratch-dir`. Inspect the
current cmux tree and relevant recent owner messages. A silent or unreadable
owner is unknown. Correlate active owners, leases, working directories, open
files and evidence holds. Preserve reported and observed use. Never add the
free-space values of roots that share a filesystem.

If the user expressly asks for an independent inspection without `diskm`, use
read-only `df`, `du`, `find`, `stat` and `lsof` as requested. Report partial
scans and errors. Those tools may identify and measure files, but do not apply
deletions. Removal still uses the canonical cleaner.

## Classify before removal

Follow the [age and unit matrix](../../../AGENTS.md#two-layers-for-operator-directed-cleanup).
Preview whole builds with `diskm scratch-sweep --expired --path ABS`.
For worktrees use `diskm worktree-archive --root ABS` and verify a non-default
GitHub archive branch by remote readback. Refuse incomplete preservation.
For a completed managed temp file use
`diskm scratch-sweep --root system-tmp --path ABS` without expiry mode.
For independent supported files preview `diskm scratch-sweep --outputs --path ABS`.
Do not use a build member as an independent file. Unsupported files stay put.

### Private backup before release

Copy only authorized, sanitized evidence. Check effective bucket access and
object visibility separately from lifecycle. Reject public read access for
private evidence. Verify the matching age-seven Delete rule for temporary
evidence. A durable private destination needs separate authorization.
Never change bucket settings. Do not upload credentials, private sessions,
user data, unreviewed archives or entire folders.

Bind review to length and SHA-256. Verify immutable bytes before sending,
then upload from that buffer or a sealed snapshot with create-only semantics.
Read the exact object generation back, compare length and SHA-256, and save
the URI, generation, digest and source identity. Recheck the original before
release and on resume. Missing or expired proof keeps the source. For a
held file, record backup only and preserve the local original.

## Apply and verify

For the free-space pass, qualify one exact path at a time using the matching
mode and registered root. Fence new producers through staging and commit. Keep the candidate if the
cleaner cannot exclude concurrent acquisition. Check identity, age, owner, lease, open files,
holds, mount and cleaner lock immediately before apply. Never use a whole-root
sweep, broad glob, unreviewed recursive upload or substitute item. Stop on
incomplete coverage or any mismatch. Preserve every boundary and report its
reason.

During the capacity pass use the same exact preview mode and path with
`--clean` only after every check passes. Recheck free space after each unit.

The oldest-quarter pass is separate from the capacity pass. Freeze a complete
per-host inventory of eligible independent loose files and completed managed
temp files. Report unmanaged temp as excluded. Count regular files once per
device/inode. Gaps, unchecked paths or truncation stop that host's quarter
pass. Select exactly `floor(N/4)`, oldest mtime first, then normalized path.
Never replace a blocked slot. Persist the selection before the first apply.

For each selected file, create a retained single-file `diskm scratch-manifest`
using `--before-epoch CUTOFF --path ABS` and the matching root. Match device, inode, size,
mtime_ns and ctime_ns against the inventory. Pin the manifest SHA-256. Keep manifest and resume state outside both
roots. Recheck identity and digest immediately before applying only that
manifest-bound relative path with
`diskm scratch-target-apply --manifest FILE --manifest-sha256 SHA --resume-state STATE --target-used-bytes 1 --path REL`.
An exit of 75 may mean queue exhaustion. Verify the actual removal receipt,
log and absence. Reconcile staged or uncertain outcomes before retry. Resume from its
checkpoint without re-freezing or supplying a new path. Report selected,
removed and withheld counts separately. Verify receipts, deletion log, path
absence and `df -kP`.

Inspect configured paths outside the cleanup roots read-only and report their
age, apparent size, allocation and holds. Do not remove them through this skill.
Report per-filesystem headroom, concurrent growth, exact removals, reasons for
holds, scan gaps and whether the requested target was reached.

Write a dated roadmap report with owner contacts, replies, unverified surfaces,
per-root before and after KiB, holds, log totals, gaps and remaining shortfall.
