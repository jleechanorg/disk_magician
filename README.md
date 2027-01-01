# Disk Magician

[Current design](DESIGN.md) · [Implementation plan](docs/sq-diskm-independent-plan-2026-12-31.md)

The active release has a **hard limit of 1,000 production lines**, including scripts.
This source builds an independent release candidate. It never calls an earlier
cleaner. Keep both installed services unchanged while the deployment gaps below remain.

Disk Magician inventories storage on macOS and Linux. The active agent identifies
whole cleanup units and arranges recovery under the [two rules](AGENTS.md).
Start with the [steering audit](docs/research/diskm-steering-audit-2026-12-31.md)
for the observed failures and evidence behind this rewrite.

## Command support

Before using a host command, match the executable digest and source revision
to a trusted build of this checkout. Existing installations may still forward
commands to a predecessor. Never invoke those routes. If the verified CLI is
unavailable, use [native inspection](skills/disk-root-cause/SKILL.md).
Leave unsupported cleanup units intact and defer jobs without admission.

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

## Home-directory compatibility

The independent CLI provides inventory, review, run and limited cleanup. It resolves `volume path scratch`, `volume verify-mount PATH`,
`scratch-dir [SUBPATH]` and `scratch-temp-file REPO PURPOSE` using the same registered
mount as `run`. A missing or mismatched mount defers resolution. A subdirectory
request rejects absolute paths, parent traversal and symbolic links. Use `run`
for managed work, including the browser and record paths it supplies.

Existing host schedules still call `scratch-sweep`, `snapshot`, `state-commit`,
`session-prune`, `evidence-holds`, `worktree-archive`, `rotate-logs` and Git pack
maintenance. These operations have no equivalent in this build. Existing worktree
creation and standalone lease workflows also need migration. Keep both installed
aliases and their schedulers unchanged until those journeys have replacements.

## Launch and recover

Use the verified candidate by its absolute path in an isolated environment. The
installed aliases can point to a different release. The [operator journeys](docs/USER_STORIES.md#independent-runtime)
describe the supported commands and limitations. All examples assume the candidate.

```sh
"$candidate" run --repo "$PWD" --purpose build --kind build --budget-bytes 2147483648 -- cargo build --release
"$candidate" cleanup --help
```

For backup-first work, `cleanup --backup-first` requires verified recovery
at any age. A supplied manifest makes recovery mandatory as well. Cleanup
is a live operation over the entire managed root. It is not a preview.

The candidate uses private `runs-v2` on Scratch and `admission-v2` under the state directory.
These directories keep the prior layout intact. Its workers do not share the
old reservation ledger. Drain previous workers before any service switch.

Admission reserves the entire budget against the smaller of Scratch and backing
free space, after a 10 GiB reserve. Each job has one measured directory. Ordinary jobs receive separate paths
for output, record and browser profile. Evidence builds use a separate build
directory inside the same budget. A failed measurement keeps the claim. The supervisor
measures allocated output periodically and at exit. This can detect overruns after
they happen. A request for a hard quota defers. Writes outside the output tree and
descendants that close inherited descriptors require additional isolation.

## Verification and deployment status

The [release workflow](.github/workflows/rust-shadow.yml) builds with Rust 1.85
on Ubuntu and macOS. The [volume fixture](scripts/tests/mounted-scratch.sh)
creates a fresh loop filesystem or APFS disk image on a disposable runner. These
integration tests need real mount boundaries, an image path, and Linux fs-verity.
Do not run the fixture against a live Scratch mount.

The installer consumes a package and an externally trusted manifest digest.
It has no build step or compatibility dispatcher. A fixture verifies that both
aliases resolve to a new Linux release. Unsigned Mac runners exercise rejection
only. The [release preflight](docs/operating-details.md#production-code-budget)
is necessary for deployment. Neither host is ready for replacement.

| Requirement | Remaining gap |
|---|---|
| Automatic reclaim | Only declared, immutable single-file builds qualify. Ordinary mutable builds, APFS files, repositories, evidence and history stay intact. |
| Recovery | The storage client protocol is exercised with a local fixture. Real private GCS retention and restore still need verification. Interrupted staging can require manual recovery from the recorded path. |
| Admission | No aggregate hard quota, automatic repair of failed measurements, or supervision of unmanaged output locations. Nested dispatch defers. |
| Installation | Signed Mac activation, coordinated rollback, scheduler migration and the existing Scratch and worktree callers still need verification. |
