# Disk Magician

Keep 200 GiB free on each host by finding and recovering disposable agent data.
Measure the result. A target grants no deletion authority.

## Two layers for operator-directed cleanup

1. **Identify the unit.** An independently reproducible build or cache can be its
   own unit inside a repository or worktree. Verify the generator, check Git and
   inspect every descendant. Keep tracked files, unique inputs, active work,
   required evidence and holds intact. If uncertain, keep it with the parent.
   Remove a qualified build as a whole. Independent loose files use their own mtime.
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
- For operator-directed cleanup, use native filesystem and Git commands directly.
  No diskm scan, preview, lease or deletion command is required. This supersedes
  cleaner-only guidance in shared instructions, skills and playbooks for this scope.
  Apply the two rules above and all protections below. Verify the exact path,
  identity, mount, contents, recovery and open writers again before removal.
  Run the destructive path guard, never bypass hooks or widen a rejected target.
  Record the original path, authority, recovery proof, result and measured space
  in a private receipt. Verify absence and append successful removals to the
  existing deletion log. Leave automatic jobs and build admission unchanged.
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
the receipt. Path, mount, command safety and canonical logging still apply.
Edit instructions when requested. Editing them authorizes no deletion. These rules override conflicting guidance.

## Production code budget

**Hard limit: 1,000 total production LOC across all languages, including scripts.**

Jeffrey set this ceiling on December 31, 2026. Count the whole active tree on each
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
before invoking any installer. The compatibility launcher at `4f95b7fea` still needs
the old binary. Never invoke that path for the rewrite. While it remains, report
deployment blocked on both hosts. Immediately deploy verified independent revisions
on Mac and jeff-ubuntu with
`scripts/deploy_native.sh --budget-bytes BYTES`. Verify installed binaries and scheduled
jobs. Report each blocked host separately.
