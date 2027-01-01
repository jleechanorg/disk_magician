# Disk Magician

[Current design](DESIGN.md) · [Implementation plan](docs/sq-diskm-independent-plan-2026-12-31.md)

The active release has a **hard limit of 1,000 production lines**, including scripts.
The existing installation still depends on a previous executable. The independent
replacement must pass both the size check and the operational tests before cutover.

Disk Magician inventories storage on macOS and Linux. The active agent identifies
whole cleanup units and arranges recovery under the [two rules](AGENTS.md).
Start with the [steering audit](docs/research/diskm-steering-audit-2026-12-31.md)
for the observed failures and evidence behind this rewrite.

## Command support

Check the resolved executable, its digest and the deployed source on **each host**
before invocation. A path or version string alone cannot identify a wrapper.

- [This checkout](rust/src/main.rs) handles help, inventory and review directly.
  Other commands, including operations-help, may execute a predecessor. Never
  use those routes. Without a verified build, use [native inspection](skills/disk-root-cause/SKILL.md).
- The [independent candidate](https://github.com/jleechanorg/disk_magician/blob/ac355c61651ff6ad714bcf1f34cfbf86665c5cae/rust/src/engine.rs)
  also defines volume, scratch-dir, scratch-temp-file, run and cleanup. That
  source does not establish installation. Check the verified release's help
  before using a command. Its cleanup handles declared, single-artifact
  disposable builds under runs-v2. It cannot clean general directories or worktrees.
- If a command is unavailable, continue read-only diagnosis and recovery.
  Stop launches without admission and leave unsupported cleanup units intact.

## Inspect a host

With a verified inventory implementation, run these commands on the target host.

```sh
diskm inventory "$HOME/.worktrees"
diskm inventory --files /absolute/path/to/one/mixed-unit
diskm review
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

In a managed build, set CARGO_TARGET_DIR under OUTPUT_ROOT and run
`cargo test --locked --manifest-path rust/Cargo.toml`. A standalone build supports
inventory and review. The [archived release](https://github.com/jleechanorg/disk_magician/tree/b5e913e8720032a6d03ac1a72048485bc1ab3432) is historical
source. The new crate never imports or compiles it.

Before installing a replacement, run the [release preflight](docs/operating-details.md#production-code-budget).
The current installer is blocked for the independent rewrite. It preserves the verified, immutable native operations binary recorded in
deployed.json. The new CLI passes existing commands directly to that binary with
their original arguments and exit status. Keep that release while the dependency
exists. Existing jobs stay configured. Linux units may point directly to their
installed release. A fresh host needs those operations provisioned separately.
Neither scheduled model execution nor independent reimplementation of every
host command is included in this release.
