# Disk Magician

Native disk inventory, history and managed cleanup for macOS and Linux.

## Current design and delivery policy

The accepted December 28, 2026 redesign is documented in a pinned
[roadmap bundle](https://github.com/jleechanorg/roadmap/tree/661db63bc98038f82c78bf319026d5c92f5bc507/diskm-redesign-2026-12-28):
[baseline](https://github.com/jleechanorg/roadmap/blob/661db63bc98038f82c78bf319026d5c92f5bc507/diskm-redesign-2026-12-28/baseline.md),
[cases](https://github.com/jleechanorg/roadmap/blob/661db63bc98038f82c78bf319026d5c92f5bc507/diskm-redesign-2026-12-28/cases.md),
[design](https://github.com/jleechanorg/roadmap/blob/661db63bc98038f82c78bf319026d5c92f5bc507/diskm-redesign-2026-12-28/design.md),
[discussion](https://github.com/jleechanorg/roadmap/blob/661db63bc98038f82c78bf319026d5c92f5bc507/diskm-redesign-2026-12-28/discussion.md),
[plan](https://github.com/jleechanorg/roadmap/blob/661db63bc98038f82c78bf319026d5c92f5bc507/diskm-redesign-2026-12-28/plan.md),
[review](https://github.com/jleechanorg/roadmap/blob/661db63bc98038f82c78bf319026d5c92f5bc507/diskm-redesign-2026-12-28/review.md),
[source](https://github.com/jleechanorg/roadmap/blob/661db63bc98038f82c78bf319026d5c92f5bc507/diskm-redesign-2026-12-28/source.md),
[specification](https://github.com/jleechanorg/roadmap/blob/661db63bc98038f82c78bf319026d5c92f5bc507/diskm-redesign-2026-12-28/spec.md),
[trace](https://github.com/jleechanorg/roadmap/blob/661db63bc98038f82c78bf319026d5c92f5bc507/diskm-redesign-2026-12-28/trace.md), and
[verification](https://github.com/jleechanorg/roadmap/blob/661db63bc98038f82c78bf319026d5c92f5bc507/diskm-redesign-2026-12-28/verification.md).
These documents describe intended outcomes; they do not prove implementation
or deployment. See [DESIGN.md](DESIGN.md) and the
[operator playbook](docs/operator-playbook.md) for the current policy and
proof boundary.

For code intended for `origin/main`, test the exact expected head and obtain
two independent reviews before a normal fast-forward push. Never force push.
After the code lands, deploy and verify the landed revision on both Mac and
`jeff-ubuntu` with `scripts/deploy_native.sh --budget-bytes BYTES`.
The accepted cleanup policy uses a four-hour minimum for atomic units, a
48-hour recovery window for qualifying evidence and unrecoverable worktrees,
and a private 60-day archive after the 30-day local session period. These are
requirements; verify deployed behavior against receipts.


## Start here

1. Read [operator policy](AGENTS.md) and [the native playbook](docs/operator-playbook.md).
2. Check live usage with `df -kP` and [attribute growth](skills/disk-root-cause/SKILL.md).
3. Check `diskm --help`, `diskm time-windows` and `diskm status --json`.
4. Use the [managed Scratch procedure](.agents/skills/scratch-space/SKILL.md)
   for builds and [the cleanup checklist](.agents/skills/diskm/SKILL.md) for previews.

## Disk history

Select the [host’s state repository](docs/operator-playbook.md#machine-specific-state-repo--where-the-ledger-lives-read-this-first-in-any-disk-investigation).
Use its existing Git history. Never create a replacement ledger to fill gaps.

```sh
diskm history --state-dir "${state:?}" --days 7 --capacity --json
diskm history --state-dir "$state" --days 7 --json
diskm reclaim-ledger --read-existing --state-dir "$state"
```

Repeat the first two commands with 30 days for longer comparisons.
The capacity samples in `snapshots/disk_snapshot.json` and the directory
observations in `ledger/topdown-5g.json` answer different questions.
Keep `reclaim/known-reclaim-dirs.md`, the deletion log and original commits.
Incomplete coverage cannot establish which directory grew.

## Engineering

See [the Rust implementation](rust/README.md) and [the earlier migration plan](docs/rust-reimplementation-plan.md).
The [previous README](https://github.com/jleechanorg/disk_magician/blob/2cba9bff80f834b2288768450bf7cf43e26144ef/README.md)
preserves historical configuration and retired commands.
