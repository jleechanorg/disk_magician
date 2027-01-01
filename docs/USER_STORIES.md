# Disk Magician user stories

## Table of contents

- [Independent runtime](#independent-runtime)
- [Worker storage observations](#worker-storage-observations)

## Worker storage observations

**Priority:** v1-critical
**Source:** Disk Magician worker storage design, 2026-12-19

As an operator investigating disk pressure, I want to compare a worker's configured output directory with its live Scratch lease and separately measure temporary Git pack growth around the run, so I can decide whether to inspect worker placement, shared Git maintenance, or both.

The operator sees a before and after observation with `in_run`, `outside_run`, or an unknown placement. The report includes allocated bytes for recognized temporary pack files and an explicit gap when the observation is incomplete. A paired summary reports the net pack change only when both observations identify the same run and pack directory. A negative or zero delta remains visible. The report does not assign shared Git growth to the worker that happened to run concurrently.

When output is outside the leased run, the operator inspects the producer's output setting and confirms ownership before changing it. When pack growth is positive, the operator checks Git maintenance and other concurrent users. When either endpoint is incomplete, the result stays unknown and does not imply cleanup eligibility. Sampling must leave the producer's runtime and lease completion behavior intact.

**Nonvisual surface:** This command-line report has no rendered interface. Its contract is described in the worker storage design and operator playbook.

## Independent runtime

### Start a producer

A caller passes a repository, purpose, kind, positive byte budget and command
to `run`. The worker receives `OUTPUT_ROOT`, `DISKM_BUILD_ROOT`,
`CARGO_TARGET_DIR` and `CARGO_BUILD_JOBS`. Ordinary jobs also receive
`DISKM_RECORD_FILE` and `DISKM_BROWSER_PROFILE_DIR` alongside `OUTPUT_ROOT`.
A producer can create the profile when needed and append to the record.
A declared single-artifact job that uses either extra channel stays local
as a mixed unit. Use `--workers` and `--memory-bytes`
for expected concurrency and memory. Mark large traversals with `--io-heavy`
to share a slot with cleanup. The admission event records
the grant, `root` and `identity` for output and `build_root` and
`build_identity` for build files. Each identity is the original device and
inode pair. Both remain in the terminal claim even if a directory is
replaced. Follow the [producer handoff](../.claude/skills/diskm-backup/SKILL.md#managed-producer-handoff)
before relying on any producer receipt.
An exit of 75 with a deferred event means the worker did not start.
An output failure produces a terminal event with the reason and code 74.
See [admission tests](../rust/tests/admission.rs).

### Reclaim an independent artifact

For a disposable build producing one file, `--disposable` precreates
`$OUTPUT_ROOT/artifact`. The producer writes that inode in place. On supported
Linux filesystems the producer may seal the finished file with fs-verity.
A replacement inode or extra entry disqualifies the whole unit. The sweep
checks age, identity, holds and immutable content again before removing it.

The default sweep continues across 128-entry batches. For an explicit single
slice use `--max-entries N`. A partial result exits 75 and the next call resumes
at the recorded name or its next lexical successor. New names behind the
cursor wait for the next cycle. Each call sorts the immediate names in the
managed root. The limit bounds unit checks, not the directory listing.
`entries_total` counts names seen at listing time. `entries_this_slice`
counts units examined. Unknown siblings remain visible in the report. The
private state under `cleanup/` records staging locations and interrupted commits.
If a move was interrupted before commit or the staged artifact still exists at restart, the sweep preserves it, moves
the pending journal to `cleanup/unresolved-<timestamp>.json` and reports
`pending_recovery`. Inspect that record and the original path before any
manual recovery. Independent siblings can continue. When a removal finishes
before the log write, the next sweep repairs the log. A failure with a pending
journal stops the current slice with status 75. Its report identifies the
original and staged paths. Check both locations before retrying.
Only the measured before and after values in the transaction describe volume
free space. Concurrent changes affect these values.

When the operator requests backup first, use `cleanup --backup-first` even
for disposable units older than 48 hours. A supplied `--manifest` also
requires recovery at any age. Never run an unqualified sweep under a
backup-first instruction. The root selects the entire runs-v2 population,
so use it only when the authorization covers that scope.

From four through 48 hours, and whenever recovery is required, the state directory must contain a private
`recovery.json` naming a `bucket`. The bucket must enforce public access
prevention, uniform bucket-level access and locked retention of at least
seven days. On Linux each storage command runs under GNU timeout with a
two-minute deadline and a five-second kill grace period. If a command
fails the local artifact stays in place. The cleaner creates
`diskm/<run-id>` without overwriting another generation. A retry can reuse
an existing object only after checking policy, generation and downloaded bytes. An optional private
manifest can identify an existing object through `entries[run-id].generation`
as a number. Both routes require a byte comparison against the pinned download.
Missing proof leaves the file in place. See [recovery tests](../rust/tests/recovery.rs).

### Verify an independent package

A release operator verifies the candidate against a trusted manifest digest,
platform and source revision with the [installer](../scripts/deploy_native.sh)
in check mode. The [installation test](../scripts/tests/independent-install.sh)
uses an isolated home and recording predecessor stubs. Each alias changes
atomically on its own. See the [remaining deployment gaps](../README.md#verification-and-deployment-status)
before considering any service change.
