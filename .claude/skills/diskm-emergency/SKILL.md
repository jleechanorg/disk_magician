---
name: diskm-emergency
description: Preserve evidence and recover space safely during a disk emergency.
---

# Disk emergency

Measure current state first with read-only `df -kP`, bounded `du`/`find`, and
`lsof`. Include exact mount, allocated and apparent bytes, open users, owner,
lease and coverage gaps. A 500-entry display cap truncates detail only: use
full walk totals and report timeouts, unreadable frontiers and omitted classes.
If a path is missing, check device and inode for a move to Trash before
crediting reclaimed space. Read preserved historical reports and snapshots
through Git history. A missing or stale report is a gap, not evidence of zero growth.

Identify the entity before considering age. Keep builds and worktrees whole.
Preserve open use, uncertain ownership, active leases, explicit KEEP, protected
state, dirty/unverified worktrees and evidence referenced by an open review.
A missing process alone is not permission to delete. Never hand-delete.

Use only supported previews: `diskm scratch-sweep --expired --path ABSOLUTE_UNIT`
for a whole eligible disposable unit; `diskm scratch-sweep --outputs --path
ABSOLUTE_FILE` for a declared independent file. Follow current policy and
cleaner holds. A refusal is not a final eligibility verdict: diagnose and
resolve it with a supported exact-scope operation; never widen scope or bypass
the cleaner. For worktrees, use
`diskm worktree-archive --root ABSOLUTE_PATH` and verify remote recoverability
and all required local content before removal. Keep unsupported or held items.

For recovery backups, use private approved GCS with exact generation-pinned
readback, checksum and receipt verification. Never upload secrets or private
session contents. Compare the terminal receipt, deletion log, path absence,
and `df -kP` before reporting recovery. Record concurrent writes, held bytes,
remaining shortfall, and incomplete inventory coverage.
