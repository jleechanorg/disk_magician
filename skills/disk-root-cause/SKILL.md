---
name: disk-root-cause
description: Explain current disk pressure, direct directory and file use, growth, and safe reclaim candidates.
---

# Disk root cause

Start from the live filesystem. Do not make a stale ledger or `diskm` a
prerequisite for answering where current bytes reside. Read-only system tools
are valid for inventory. Use `diskm` for cleaner qualification and any removal.
State observations, historical context, and inferences separately.

## Read-only inventory

On each host, record timestamp, hostname, mount and filesystem, total, used
and available bytes with `df -kP` and `mount`/`findmnt`. Use bounded `du`,
`find`, and `lsof` to inventory requested roots and identify large files and
open users. Read existing ledger and snapshot files from the state repository
through Git history or the supported `diskm reclaim-ledger --read-existing`
reader. Use GitHub/GCS only for verified recovery checks. Do not invoke retired
native scan, status, history, frontier or preview commands. A timeout or
permission failure is partial coverage, never zero use. Preserve APFS shared
volume distinctions and Linux loop backing; do not sum overlapping roots.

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

Compare existing snapshots only when host, mount, coverage boundary and
allocation measure match. Distinguish current measurements from historical
inference. Missing or incomplete history cannot establish growth. Keep a
residual when measured leaves do not reconcile with `df`; it is unexplained
space, not reclaimable data.

## Answer

Lead with current free space and the largest verified consumers. Give exact
paths, sizes, newest content times, likely producers, holds and open users.
Compare 7- and 30-day floors only when valid compatible history exists. Name
the next independently verified candidate and the exact cleaner preview needed.
Do not call age alone proof of safety. Never mutate files with `du`, `find`,
`rm`, `mv` or an ad-hoc cleaner. Any approved removal goes through `diskm` and
must be remeasured with `df` and reconciled with its deletion receipt.
