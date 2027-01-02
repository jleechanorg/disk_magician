# Disk Magician

Keep 200 GiB free on each host by finding and recovering disposable agent data.
Measure the result. A target grants no deletion authority.

## Two layers for operator-directed cleanup

1. **Identify the unit.** Keep each repository, worktree or build whole, including
   nested caches, builds and captures. Verify membership with Git and inspect
   descendants. If membership is unclear, preserve the unit. Independent loose
   captures can be considered file by file.
2. **Use the newest meaningful content change.** Ignore metadata-only activity.
   Keep anything younger than four hours, even under pressure. At four hours, recover
   and reclaim. Through 48 hours inclusive verify private GCS or GitHub recovery for
   nonempty units. After 48 hours only disposable material can expire directly.
   A backup-first request requires verified recovery even after 48 hours.
   Preserve code and needed evidence at any age. Recheck changes before removal.

Never wait for owner identity, release, approval files, leases, producer exit or completion
journals. A heads-up is informational. Check open handles for writes. If content changes,
recalculate age and refresh recovery. Investigate runtime refusals without widening scope.

## Do the work

- Use [disk-root-cause](skills/disk-root-cause/SKILL.md). Inventory every requested mount
  directly, including home, temp, Scratch, repositories and unregistered paths. Examine
  files and descend every real directory ≥100 MiB. Treat symlinks as leaves.
- Use [diskm-backup](.claude/skills/diskm-backup/SKILL.md). Verify GitHub recovery before
  removing a repo or worktree, including dirty, ignored source, local refs, LFS and
  submodules. Regenerable ignored files need no preservation. Verify needed media and
  evidence in private GCS with seven days from upload. Reuse verified copies.
- Use the [cleanup checklist](.agents/skills/diskm/SKILL.md). Inspect with native tools.
  Recheck exact paths through a verified independent canonical cleaner. Never
  hand-delete, invoke a predecessor, or bypass a refusal. Report unsupported
  units and continue independent work. Check the destructive path guard, mount,
  identity, contents, holds, recovery and open writers before removal.
  Verify absence and the canonical deletion log. Record the original path,
  authority, recovery proof, outcome and before/after free space privately.
- Report exact paths, provenance, age, allocated versus apparent bytes, old versus
  eligible bytes, largest files and net change from df. Count shared space once.
  Follow the [operator playbook](docs/operator-playbook.md) and [operating details](docs/operating-details.md).

## Authority and protections

Preserve explicit KEEP, secrets, unreadable paths, shared assets, Trash boundaries,
protected databases and stores, Claude memory and active sessions. Ordinary private
history stays local for 30 days. At expiry verify private upload, then remove locally.
Keep the remote copy for 60 days from upload. Follow the [protected paths and exceptions](docs/operating-details.md#protections).
A live human saying `DELETION APPROVED` may override cleaner holds for anything
they choose, including items outside a previously qualified list. Record approval in
the receipt. Preserve automatic jobs and build admission. Path, mount, command safety and canonical logging still apply.
Edit instructions when requested. Editing them authorizes no deletion. These rules override conflicting guidance.

## Production code budget

**Hard limit: 1,500 total production LOC across all languages, including scripts.**

Jeffrey set the ceiling on December 31, 2026 and raised it to 1,500 on January 1, 2027. Count the whole active tree on each
change. Include the CLI, helpers, installers and scheduled code in that one total.
Keep net non-Rust growth at or below 250 lines per change as well. If either check
fails, remove scope or simplify before landing. Never hide active code in tests,
skills, CI or the archive, compress lines to pass, or delegate to an old binary.
Follow the [counting rules](docs/operating-details.md#production-code-budget)
and [design](DESIGN.md). Keep the policy and CI enforcement synchronized.

## Development and deployment

Use [Scratch space](.agents/skills/scratch-space/SKILL.md) and the [development rules](docs/operating-details.md#development).
Jeffrey authorized direct landing on December 28, 2026. Fetch origin/main, test the
exact diff and get two independent approvals. Recheck the head and fast-forward main
normally. If it moved, refresh, retest and renew review. Never force push or open a PR.
For each main advance, check the [release preflight](docs/operating-details.md#production-code-budget)
before invoking any installer. A passing size check alone does not qualify
a release. Require [host acceptance](docs/sq-diskm-independent-plan-2026-12-31.md#review-and-cutover)
including signed packages, safe rollback, migrated callers and scheduler proofs.
Report blocked hosts separately and leave their existing services unchanged.
For eligible releases, deploy immediately on Mac and jeff-ubuntu with
`scripts/deploy_native.sh --package DIR --manifest FILE --manifest-sha256 HEX`.
Use the trusted digest from the release channel. Verify each installed binary,
both aliases and scheduled jobs. Never invoke a predecessor.
