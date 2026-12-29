---
name: disk-root-cause
description: Explain current disk pressure, direct directory and file use, growth, and safe reclaim candidates.
---

# Disk root cause

Start from the live filesystem. Do not make a stale ledger or `diskm` a
prerequisite for answering where current bytes reside. Read-only system tools
are valid for inventory. Use `diskm` for cleaner qualification and any removal.
State observations, historical context, and inferences separately.

## Parallel first pass

On each host, collect these independent views concurrently. Capture timestamp,
hostname, exact mount, filesystem, total, used and available bytes.

1. Physical capacity and mount map: `df -kP`, plus `mount` or `findmnt`.
2. Direct directory allocation: bounded depth-first `du` or an `lstat` walker
   rooted at the requested volume and the relevant configured home roots.
3. Largest individual files, newest writes, and open-file/process holders.
4. Existing snapshot history and deletion receipts, if available. Read the committed
   report with `diskm reclaim-ledger --read-existing --state-dir "${state:?}"`.

Include Mac `/System/Volumes/Data`, its registered Scratch volume, and `/private/tmp`.
Report the APFS container and shared-volume relationship. APFS private bytes are
not the same as apparent size or allocated blocks. Do not sum shared siblings.
On Linux include `/`, registered Scratch, `/tmp`, and requested home roots. State
when the Scratch image is a file consuming root capacity. Verify mount identity.

Example safe probes:

```bash
date -u
hostname
df -kP
findmnt -T "$HOME"             # Linux
mount                            # mount boundaries
du -x -k -d 2 /Volumes/diskm-scratch 2>&1 | sort -nr | head -80  # macOS
du -x -k --max-depth=2 /home/jleechan/Scratch 2>&1 | sort -nr | head -80 # Linux
lsof -nP                         # open paths and processes
```

Prefer bounded, concurrent scans of independent roots, with low priority under
load. Record each command, start/end time, root and limits. Do not send large
walks through an overloaded host. A timeout is partial coverage, not zero use.
Never cross a mount unless it is a separately requested root. Never follow
symlinks as directory traversal. Report permission failures, protected roots,
stopped paths, depth/entry/time limits, and changing data explicitly.

## Measure entities correctly

Report apparent bytes and allocated bytes separately. Count hard-linked file
inodes once per filesystem for reclaimable allocation. Identify shared hardlinks
because deleting one pathname may free zero bytes. Directories summarize
contents and must not be added again to their descendants. Show at least the
largest leaves under large directories until the cause is clear.

Loose media and evidence can be aged by each regular file's own mtime. A recent
neighbor does not refresh a loose file. Builds and worktrees are atomic entities:
their required files work together. Do not propose splitting one into old and
young files. For a build report the lease, finish state and owner. For a
worktree report dirtiness, current users and remote verification. Unknown use is
not inactivity. Respect open files, working directories, explicit KEEP, secrets,
session stores and evidence holds. A backup does not clear a hold.

Use the [two-layer policy](../../AGENTS.md#two-layers-for-operator-directed-cleanup) and the configured content floor. Under
pressure, a completed unused disposable build may be reclaimed whole after its
minimum age and lease checks. A clean worktree requires verified GitHub HEAD
ancestry before removal. Sanitized, authorized loose evidence may be copied
individually to approved GCS with create-only semantics and verified exact
generation, size and SHA-256. At the cutoff, ordinary eligible loose files may
expire by their own mtime. Builds and worktrees remain atomic. Report when the
installed cleaner cannot safely qualify a class. This analysis alone removes
nothing.

## Historical attribution

After the live inventory, compare it with the best existing snapshot at the
same mount and host. Read the ledger's capture time, coverage, exclusions,
floor definition and component set. A stale or incomplete history cannot say
what grew or establish a floor. Show current use even when history is absent.

For comparable snapshots compute per-root deltas using the same coverage
boundary and allocation measure. Distinguish genuine growth from newly measured
paths, missing subtrees, filesystem changes, APFS purgeable accounting and
shared-volume movement. Preserve non-overlapping bucket boundaries. Keep a
residual when measured leaves do not reconcile with `df`; it is unexplained
space, not reclaimable data. If files change during the scan, record before and
after `df` and call the inventory non-atomic.

## Answer

Lead with current free space and the largest verified consumers. Give exact
paths, sizes, newest content times, likely producers, holds and open users.
Compare 7- and 30-day floors only when valid compatible history exists. Name
the next independently verified candidate and the exact cleaner preview needed.
Do not call age alone proof of safety. Never mutate files with `du`, `find`,
`rm`, `mv` or an ad-hoc cleaner. Any approved removal goes through `diskm` and
must be remeasured with `df` and reconciled with its deletion receipt.
