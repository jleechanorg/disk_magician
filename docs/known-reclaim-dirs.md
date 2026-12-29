# Known reclaim directories (how to read the per-host ledger)

Read the existing per-host ledger alongside live filesystem measurements and
scheduler receipts. The [December recovery](recovery-2026-12-28.md) explains
how a large historical cleanup can coexist with a nearly full disk.

## Read the existing record

Use the [host state repository](operator-playbook.md#machine-specific-state-repo--where-the-ledger-lives-read-this-first-in-any-disk-investigation).
Check the host identity and generation date before relying on any entry.

Use `diskm reclaim-ledger --read-existing --state-dir "${state:?}"` for the
existing report. Read historic snapshot and ledger files through Git history;
do not invoke retired native history or frontier commands. Preserve the report,
`reclaim/directory-ledger.json`, snapshots, Git history and deletion logs. A
missing or stale report is a gap; continue direct measurement.

Repeat the history commands with 30 days for a longer comparison. The reader
displays the existing `reclaim/known-reclaim-dirs.md`. Preserve the full
`reclaim/directory-ledger.json`, snapshot history, Git history and deletion logs.
A missing or stale report is a gap. Continue direct measurement.

## Interpret the historical sections

| Section | What to check today |
| --- | --- |
| A. Uncovered or protected paths | Identify current ownership, mounts and holds before qualifying anything. |
| B. Growth and top-down measurements | Compare complete inventories of the same filesystem. Historical watchlists may be incomplete. |
| C. Cleaned roots | Consult deletion logs for repeatedly growing directories. Old script names describe past actions. |
| D. Regrows fast | Use repeated cleanups as a lead. Measure the current writer and growth rate before acting. |

Use the [native cleaner boundaries](operator-playbook.md#native-cleaner-boundaries)
to choose a supported preview. A historical removal grants no permission to
repeat it. Keep worktrees and builds whole and verify required backups.

## Caveats

- The deletion log undercounts removals that bypass logging primitives (agent `rm` commands carry no sizes) and, before the central-logging change, worktree reaps recorded only in `worktree_guard.log`.
- Compare free space before and after cleanup with `df`. Concurrent writes can offset removals listed in C.
- Cleanup alone rarely reaches a large free-space target when producers refill 10-20 GiB per hour; the producers need admission control.
- The Mac and a Linux host keep separate ledgers; neither includes the other's deletions.
