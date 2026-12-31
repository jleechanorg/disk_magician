# Disk Magician

Disk Magician inventories storage on macOS and Linux. The active agent identifies
whole cleanup units and arranges recovery under the [two rules](AGENTS.md).
Start with the [steering audit](docs/research/diskm-steering-audit-2026-12-31.md)
for the observed failures and evidence behind this rewrite.

## Inspect a host

```sh
diskm inventory "$HOME/.worktrees"
diskm inventory --files /absolute/path/to/one/mixed-unit
diskm review
diskm operations-help
```

Use disjoint roots. The inventory streams JSON Lines for every directory, symlinks,
special files and regular files of at least 100 MiB. Explicitly requested files
always appear. Each directory includes its descendants. Hard-linked regular files
contribute allocated bytes once, on first encounter. Apparent size counts names.
Allocation is based on filesystem blocks and can include shared extents. Do not
sum overlapping rows or infer recoverable bytes from these numbers.

A scan reports inaccessible paths and filesystem boundaries and exits nonzero on
partial coverage. Scan other mounts explicitly. Git administration, directory changes and working data
have separate modification times. Check meaningful changes and enclosing units
before applying the age rule. Paths in the output are data, never commands.

## Act with an agent

Use the [diskm skill](.agents/skills/diskm/SKILL.md) in the active agent session.
The `review` command prints that procedure. It launches no provider and grants no
authority. The [backup skill](.claude/skills/diskm-backup/SKILL.md) describes
verified recovery. The [playbook](docs/operator-playbook.md) records the installed
operations and limits. A standalone repository may be visible but unsupported by
the installed worktree cleaner. Record the gap and continue other units.

## Build and upgrade

The rewrite branch implements standalone admission (`diskm run`), Scratch
lifecycle (`scratch-new`, `scratch-dir`, `scratch-lease`, `scratch-finish`,
`scratch-temp-file`), `worktree-new`, `inventory`, `snapshot`, `writers`,
`time-windows`, `maintenance`, `capabilities`, `scratch-sweep`, `session-prune`,
`rotate-logs`, `git-temp-packs`, `evidence-holds`, `state-commit`,
`state-publish`, `volume`, and `review`. Unknown commands return exit 2 and never
forward to a previous installation. The archived release is historical source
only and is not imported or compiled.

`diskm capabilities` reports platform-supported controls and explicit gaps.
Without a verified per-run hard allocation boundary or filesystem write barrier,
physical removal is never credited; eligible units remain journaled
`retired_pending` or are restored.

In a managed build, set `OUTPUT_ROOT` and `CARGO_TARGET_DIR` under an admitted
scratch allocation and run `cargo test --locked --manifest-path rust/Cargo.toml`.
On CI the workflow sets these under the runner temp directory; headless hosts
use hosted CI until the independent release can admit local jobs.
