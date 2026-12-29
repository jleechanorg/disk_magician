# Disk Magician Rust CLI

Build the native `diskm` executable with the repository's locked dependencies
and the supported Rust toolchain:

```bash
cargo build --locked --manifest-path rust/Cargo.toml
cargo fmt --manifest-path rust/Cargo.toml --check
cargo clippy --locked --manifest-path rust/Cargo.toml -- -D warnings
```

The age index uses system SQLite. Keep build output on Scratch when testing on
an operator host. The commands below can run from the new build path in a
disposable test environment.

## Managed Git worktrees

Run `diskm worktree-new REPO BRANCH [--base REF] [--name NAME]` with a local
repository or one of its linked checkouts. Success prints the absolute path
under `~/.worktrees/<repo>/<name>`. The default name replaces branch slashes
with dashes. Use a fresh name. Existing directories and checkouts are preserved.

An existing local branch rejects `--base`. A branch found only on origin
tracks its remote tip. For a new branch the start point is the explicit base,
then origin/HEAD when available, then the main checkout’s HEAD.
The command reads local refs and does not fetch.

Creation checks free space on the destination volume, records an owner lease
before Git populates the directory and applies configured sparse exclusions.
The legacy `WORKTREE_ADMIT_MIN_GB` and `WORKTREE_ADMIT_WARN_GB` thresholds
default to 10 and 25 GiB. Low space below the minimum returns 75.
Check the exit status before using stdout. If sparse checkout fails after
registration, stderr identifies the retained checkout for inspection.

## Inventory and configurable age

```bash
diskm scratch-index refresh --root scratch
diskm scratch-search --root scratch --older-than 6h --limit 100
diskm scratch-index refresh --root system-tmp
diskm scratch-search --root system-tmp --older-than 12h --limit 100
```

The index stores exact paths, filesystem birth and modification timestamps,
and coverage. A directory's effective age includes descendant file and
directory changes. Search reads the published SQLite generation without
walking the root. Publication does not wait for a busy database. The cursor
preserves its original cutoff and generation.

```bash
diskm scratch-qualify --older-than 6h --paths-from candidates.nul --jobs 4
diskm scratch-manifest --before-epoch 1795300000 --path /path/to/selected/artifact
```

The path file is NUL-delimited and contains exact absolute paths. Qualification
preserves input order and reports age, identity and coverage. Managed files can
receive an advisory `remove` verdict. Apply rechecks the lease, identity, active
use, evidence holds, and staging-root protection.

## Managed work and deployment

Follow the [managed run procedure](../.agents/skills/scratch-space/SKILL.md).
Use the admitted `OUTPUT_ROOT` for every worker. Stop on refusal. The supervisor
finishes the lease after the child exits and evidence handoff succeeds.
Check a run with `diskm scratch-lease PATH`. A released build is one cleanup
unit, including all its nested outputs. Automatic cleanup starts at four hours
and honors longer windows. See the [operator policy](../AGENTS.md).

After testing and the two independent reviews, fast-forward the verified
commit to main. Run `scripts/deploy_native.sh --budget-bytes BYTES` on each
host. The script allocates its own managed build. Check the installed hashes,
source revision and loaded jobs on each host.

## Observed disk capacity is not classified inventory

The macOS snapshot timer measures `/System/Volumes/Data`; Linux measures `/`.
Manual snapshot paths stay explicit. APFS available bytes may be shared across
volumes. After the existing state-commit job saves scoped snapshots, run
`diskm history --capacity --state-dir BACKUP_REPO --days 7` (or `--days 30`).
The minimum is over observed captures for the reported host, filesystem source
and mountpoint, not over every moment or every day. Default `history` still
requires a complete top-down ledger; scheduled snapshots attempt one paired directory capture. No old samples are rewritten.

For bounded expiry preview, run `diskm scratch-sweep --expired --path ABSOLUTE_PATH`
on a whole eligible Scratch unit. The original content floor and all holds
apply; a preview is not deletion authority. Only the full expired sweep recovers
interrupted stages. The systemd supervisor allows headroom beyond the native
deadline for a terminal receipt. A stalled global open-file probe still holds
a candidate; do not infer it is safe from a timed-out listing.
