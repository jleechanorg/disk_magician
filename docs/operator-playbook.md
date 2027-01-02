# Disk Magician operator playbook

Start with the [repository instructions](../AGENTS.md). Use this playbook for the operating procedure and historical context. See [Find a Scratch creator](#find-a-scratch-creator) for attribution.

**Measurement invariant (hard):** For a complete size, age, or reclaimability claim, recurse every real directory at or above 100 MiB until the measured directories are strictly under 100 MiB or each remaining leaf is a file. Exactly 100 MiB descends. If descent cannot finish, report incomplete coverage. Details: the measurement rule below.

## One operational entry point — `diskm` (hard)

Start scans directly on the filesystem using the [attribution skill](../skills/disk-root-cause/SKILL.md).
Use the Disk Magician CLI for cleanup, safety checks and scheduled maintenance. Reuse an existing
subcommand first. If a capability is missing, extend the same CLI and test its
dispatch, safety gates, and outcomes; never invent an ad-hoc runner, parallel
workflow, or separately operated script. Existing scripts are implementation
helpers behind the CLI, not additional interfaces agents must discover.

Use `diskm`. Verify `diskm` and `disk-magician` resolve to the same native build. Keep scheduled jobs on that shared dispatcher.
New operational commands and scheduler integrations must use this shared
dispatch. Migrate legacy direct-script schedules with behavior and safety
checks; their current existence is not permission to add more. Build, package,
and isolated test harnesses may call internal files directly.

## First checks

Run [the native checklist](../.agents/skills/diskm/SKILL.md) on each host.
Compare receipts to the deletion log and concurrent free-space change.
If no bytes qualify, report the actual holds, unsupported paths, gaps and
producer growth. A zero exit alone cannot establish successful reclamation.

## Agent Scratch placement

Use the [Scratch procedure](../.agents/skills/scratch-space/SKILL.md) for mount
verification, managed runs and evidence handoff. Quotas limit Scratch usage.
The backing filesystem can still fill through other writers. Preserve the
emergency reserve and verify both the quota and physical free space.

### Find a Scratch creator

Use `diskm scratch-lease PATH` with the exact root from an admission receipt.
Check the recorded producer and current liveness independently. Shared paths
can have creator hints with no lease. A directory swap can invalidate attribution.
Older leases may lack creator data.

Use a short descriptive `DISKM_CREATOR` label. The default comes from the
calling process. The working directory and available session hints help locate
the conversation. `DISKM_SESSION_ID`, `CODEX_THREAD_ID`, `CODEX_SESSION_ID`,
`CLAUDE_CODE_SESSION_ID`, `CMUX_WORKSPACE_ID` and `CMUX_SURFACE_ID` can be
inherited from another process. Keep secrets out of these fields. Treat them
as leads and verify current use independently before cleanup.

### Optional worker growth pilot

For one explicitly opted-in build, observe output placement and shared Git
temporary-pack allocation independently. Sampling has its own short timeout
budget. It runs before and after the worker without reducing the worker's
configured timeout. Sampling errors are recorded as unknown. The worker's
result and lease finish callback are preserved. The summary describes
co-occurring pack changes and does not identify the writer.

The supervisor supplies `sample_growth` by running the native command with
captured output bounded to 64 KiB, a supervisor-supplied deadline and strict JSON field
validation. It accepts exit 0 or 75 only when stdout is one complete v1 JSON
object and stderr is empty. For exit 75, valid placement may be retained while
the pack fields are unknown. Malformed, oversized, timed-out or failed samples
are unknown. Use only the checkout's verified primary object store, after
checking `objects/info/alternates`; skip alternate stores and protected roots.
Never log command output or supplied paths.

This standard-library helper pairs samples returned by that callback. Integrate
it only into a supervisor that already owns the build's output setting,
deadline and lease finish callback. Its observation budget is independently
bounded and cannot take time from the worker or its finish handler.

```python
def sample_growth(diskm, run, output, pack, timeout):
    """Return one bounded CLI sample, or None when it is incomplete."""
    import json
    import os
    import selectors
    import subprocess
    import time

    if not 0 < timeout < float("inf"):
        return None
    try:
        process = subprocess.Popen(
            [diskm, "growth", "--run", run, "--output", output,
             "--pack", pack],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
    except OSError:
        return None
    selector = selectors.DefaultSelector()
    selector.register(process.stdout, selectors.EVENT_READ)
    selector.register(process.stderr, selectors.EVENT_READ)
    output, errors = bytearray(), bytearray()
    deadline = time.monotonic() + timeout
    try:
        while selector.get_map():
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                process.kill()
                process.wait()
                return None
            for key, _ in selector.select(remaining):
                chunk = os.read(key.fileobj.fileno(), 4096)
                if not chunk:
                    selector.unregister(key.fileobj)
                    key.fileobj.close()
                    continue
                target = output if key.fileobj is process.stdout else errors
                target.extend(chunk)
                if len(target) > 65536:
                    process.kill()
                    process.wait()
                    return None
        return_code = process.wait(timeout=max(0, deadline - time.monotonic()))
    except subprocess.TimeoutExpired:
        return None
    finally:
        selector.close()
        if process.poll() is None:
            process.kill()
            process.wait()
    if errors:
        return None
    if return_code not in (0, 75) or output.count(b"\n") != 1:
        return None
    try:
        value = json.loads(output)
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None
    if not isinstance(value, dict) or type(value.get("v")) is not int or value["v"] != 1:
        return None
    if return_code == 0 and value.get("gap") is not None:
        return None
    if return_code == 75 and not isinstance(value.get("gap"), str):
        return None
    return value


def run_growth_pilot(diskm, run, output_at_start, output_at_finish, pack,
                     worker, finish, emit, sample_timeout):
    """Run one opted-in job; each sample has its own fixed time budget."""
    import time

    def sample(output):
        if output is None:
            return None
        try:
            started = time.monotonic()
            v = sample_growth(diskm, run, output, pack, sample_timeout)
            if time.monotonic() - started > sample_timeout:
                return None
            if not isinstance(v, dict) or set(v) != {
                "v", "run", "pack", "placement", "gap", "temp_files", "allocated_bytes"
            } or type(v["v"]) is not int or v["v"] != 1:
                return None

            def unsigned(n):
                return type(n) is int and 0 <= n < 2**64

            def identity(pair):
                return isinstance(pair, list) and len(pair) == 2 and all(map(unsigned, pair))

            if not identity(v["run"]) or v["placement"] not in ("in_run", "outside_run"):
                return None
            if v["gap"] == "pack":
                return v if all(v[k] is None for k in ("pack", "allocated_bytes", "temp_files")) else None
            if v["gap"] is not None or not identity(v["pack"]):
                return None
            return v if unsigned(v["temp_files"]) and unsigned(v["allocated_bytes"]) else None
        except Exception:
            return None

    before = sample(output_at_start)
    try:
        result = worker()
        return_code = result if type(result) is int else 0
        return result
    except BaseException:
        return_code = 1
        raise
    finally:
        try:
            after_output = output_at_finish()
        except Exception:
            after_output = None
        after = sample(after_output) if after_output is not None else None
        delta = None
        if before is not None and after is not None:
            same_run = before["run"] == after["run"]
            same_pack = before["pack"] == after["pack"]
            complete = before["gap"] is None and after["gap"] is None
            if same_run and same_pack and complete:
                delta = after["allocated_bytes"] - before["allocated_bytes"]
        try:
            emit({
                "placement_before": before["placement"] if before else None,
                "placement_after": after["placement"] if after else None,
                "shared_temp_delta_bytes": delta,
            })
        except Exception:
            pass
        finally:
            finish(return_code)
```

The parent test extracts and exercises this exact example. Do not activate it
fleet-wide until ten opted-in jobs have at least nine independently validated
pairs, no false classifications, unchanged producer and lease results, and
measured sampling overhead. Missing observations count as gaps.

Shared attribution needs writable private state and a filesystem that reports
directory birth time. A missing record leaves the creator unknown. It does
not change whether the folder can be used or reclaimed.

## Mac scheduled access

The launch agents use the signed executable at `~/.local/bin/diskm`.
`disk-magician` links to that same file. The versioned copies under
`~/.local/libexec/diskm-native` are for rollback. Granting access to a
versioned copy can leave a subsequent deployment without permission.

If the scheduled job reports a gap for the current user’s Scratch Trash,
check the launch agent’s program path and the macOS privacy log. For an
access denial, the operator can add `~/.local/bin/diskm` in System Settings
→ Privacy & Security → Full Disk Access. This is a broad permission. A
successful terminal scan alone does not verify access from launchd.

Use the same signing identity for updates. `scripts/deploy_native.sh`
uses Apple Development by default. Set `DISKM_CODESIGN_IDENTITY` to select
a specific installed identity when needed. Verify the new signature with
`codesign --verify --strict ~/.local/bin/diskm` and inspect the designated
requirement with `codesign -dr - ~/.local/bin/diskm`. Compare it with the
previous build and verify the next scheduled receipt after any change.

## Independent media and evidence

Treat builds and worktrees as whole units. Configure only directories that
contain declared independent captures, using relative paths outside `runs`.
Keep shared workspaces, source, profiles and mixed-use directories out. Use
`diskm scratch-sweep --outputs --path ABSOLUTE_FILE` for an independently
reviewed file. This command does not upload or create a private backup.
Preserve active, held, or uncertain files. For durable recovery, use the
approved private GCS route and independently verify object generation, size,
and checksum before any separately authorized removal.

List closed handoff directories in `scratch_independent_media_roots`.
Only enroll producers that take the shared `evidence-holds.lock` when
publishing leases. Files younger than the content floor stay local.
From four hours onward, removal requires a verified private seven-day backup.
The hourly unscoped expiry job runs this pass automatically.

```json
{
  "scratch_independent_media_roots": ["loose-captures"],
  "scratch_private_media_offload": {
    "bucket": "your-private-bucket",
    "prefix": "agent-evidence-7d",
    "audience_sha256": "replace-with-reviewed-policy-hash",
    "reviewed": {}
  }
}
```

Map each exact relative path such as `loose-captures/shot.png` to its lowercase
SHA-256 in `reviewed`. Require enforced public access prevention and uniform
access. Review direct and inherited grants before approving an audience.
`audience_sha256` pins the compact JSON array containing the gs:// bucket URI,
the project ancestor list from gcloud, then an array of IAM policies (bindings
only) for the bucket followed by those ancestors in order. Use sorted object
keys and UTF-8. Disabled or unreadable IAM checks, changed grants and managed
folders block transfer. A policy hash cannot detect a membership change within
an existing group. Reconfirm membership as part of access review.

Temporary backup requires an age-seven Delete rule covering the exact object
with no conflicting or unverified restrictions. The temporary handoff rejects durable policies.
The job uses fresh create-only objects and checks generation-pinned downloads.
The cleaner records the pinned URI and digest under
`media-<inode>-<sha256>.json` in the state directory before staging.
A changed digest restores the file. Without configuration or a verified
copy, captures stay local at every age.

Worktree removal requires verified GitHub recovery for required work, refs,
dependencies and ignored source. Rebuildable ignored directories may be
excluded only when their contents are wholly reproducible; credentials,
unknown ignored files and LFS/source dependencies stay local. Inspect status,
open use, holds and consumers before using `diskm worktree-archive`.

### Cleanup age settings

Edit the existing JSON object in `~/.config/disk-magician/config.json` on each host.
Keep the existing storage and recovery settings. The two optional fields are shown
here with their defaults.

```json
{
  "content_floor_hours": 4,
  "evidence_backup_hours": 48
}
```

Use integer hours, minimum 4 and maximum 8760. The backup limit must be at least
the floor. Invalid values stop cleanup. For one process, the environment overrides
the matching field. Check the effective settings in seconds with:

```sh
diskm time-windows
DISK_MAGICIAN_CONTENT_FLOOR_HOURS=6 DISK_MAGICIAN_EVIDENCE_BACKUP_HOURS=72 diskm time-windows
```

The next scheduled invocation reads the file. A stricter `--min-hours` delays
eligibility. Below the floor keep the whole unit. From the floor through the
backup limit inclusive, nonempty Scratch and temporary units need verified
recovery. A missing backup reports `backup-required` and leaves the unit in
place. Older disposable content can expire directly. Worktrees always require
GitHub recovery. Evidence and independent media retain private recovery at
every age. Conversation retention, explicit holds and the exact operator
override are separate. Unreviewed local files are never uploaded automatically.

### Exact cache recovery

For a finished, idle cache directly under `~/.cache`, use the same exact path and
private manifest for preview and cleanup. The manifest must name that directory,
a run key and every file with its SHA-256 and generation-pinned private GCS
recovery (directly or by archive member). No local fallback, discards, links,
repositories or protected data. The hourly sweep does not discover this root.

```sh
diskm scratch-sweep --expired --path "${cache:?}" --verified-handoff "${manifest:?}"
```

Recheck the preview, holds and recovery before adding `--clean` for an authorized
removal. An explicit `worktree-archive --root` on a standalone repository reports
`standalone_repository`. It cannot remove the primary repository as a linked checkout.

### Recording recovery

Keep the exact build or evidence manifest in
`~/.disk_magician_state/owner-clearances/<run-directory-name>.json`.
When every regular file has verified remote recovery, no separate owner
acknowledgement is needed. For reviewed uploads or discard instructions,
the matching `<run_key>.sha256` contains `APPROVED <SHA-256 of manifest bytes>`
and a newline. Keep both files private (0600). Scheduled and exact checks
use the same approval. For an exited, unheld evidence run a missing finish
record alone does not invalidate the handoff. An active producer, conflicting
hold or failed recovery check still blocks removal.

For a released native worktree, record the owner's explicit release under
`owner-clearances/<lease filename stem>.sha256` in the same format, hashing
the exact `worktree_leases/<stem>.json` bytes. This retires only that lease
for archive checks. Preserve all other leases, open use and GitHub checks.
Finder metadata and verified links to shared Git assets stay with the unit.
Untracked source and tracked edits still block removal.

### Operator-approved early build release

Only on live operator approval for the exact paths, use
`diskm scratch-sweep --expired --path "$run" --release-build "DELETION APPROVED"`
and inspect the preview before adding `--clean`. This waives age for an
exited producer's finished native build only. The receipt records the approval.
It does not release evidence, active builds, archives or protected files.
Ordinary expiry also accepts abandoned builds whose owners exited and
whose finish and content meet the four-hour floor. For early release of an abandoned
build, supply `--verified-backup "$private_dir"` with one exact target.
The directory must be private, outside Scratch and contain
`contents.json` mapping each owner-selected relative path to
`[byte_count, lowercase_sha256]`. Confirm the selected set is sufficient
for recovery. The cleaner verifies the listed files against both the run
and the copy, then rechecks the manifest and staged bytes before removal.
A successful check covers only listed files. Preview first. The operator
must still approve release and the cleanup owner runs the command.

When rustc generates a filename containing `.db` in its hash, early release
also requires a regular `.rcgu.o` file with a Mach-O object header. Without
that approval the database-name protection stays in effect.

## Scheduled recovery and alerts

Run `diskm writers` twice to compare allocations of regular files still open
for writing by the current user. The first sample establishes a baseline.
The manual and timer samples have separate checkpoints. The measured
process is an observed holder, not proof of exclusive authorship. Closed,
shared, unreadable or newly opened files cannot supply comparable deltas.
Only matching device, inode, PID, start time and command pairs contribute.
These observations can block a pause but never authorize signalling a PID.
Use `python3 -B scripts/tests/live_writer.py` for the real two-sample check.

`diskm alert-drill` sends a **live** labeled self-text and requires explicit
operator authorization. It uses the enrolled host route and a durable claim
before dispatch. Replay reads the same receipt without sending again.
Pending or uncertain delivery returns exit 75. Verify Messages before
drawing conclusions. Never remove the claim to retry.


On macOS compare APFS container occupancy and the registered Scratch quota
separately. Data volume usage alone excludes other volumes in the container.
On Linux check the loop mount and backing filesystem separately. Never sum
these percentages. Scheduled worktree cleanup archives whole eligible
worktrees. Sparse checkout is a manual operation.

Admission requires at least 10 GiB free on every affected filesystem after
the new budget and outstanding reservations. Check the smallest free pool.
A high usage percentage alone does not block admission. Let `diskm run`
check the current budget instead of waiting for a percentage threshold.

During managed runs the supervisors share a capacity check governed by
`WRITER_SAMPLE_INTERVAL`. A crossing at 70%, 80% or 90%, or recovery below
75%, wakes the installed pressure job. Its normal timer remains the fallback.
Check `writer-watch.json` for measured pools and `pressure-observation.json`
for the latest decision. A wake request does not prove a sweep completed.
Hourly and pressure cleanup share a lock. A competing pass records partial
coverage and cannot authorize a pause. Only the live supervisor of a managed
build can pause its group. Nomination and the final pause check both require
at least 90% usage and less than 10 GiB free on the growing, affected pool.
Unattributed growth remains visible. The alert and recovery thresholds are unchanged.

Configure the file actually used by each job. On Linux check the service's
`DISK_MAGICIAN_CONFIG` override as well as the default config. Only register
closed, independent media roots. The uploader looks up a previously reviewed
SHA-256 for each relative path. Use the Scratch-relative name for media and
the home-relative name including the store for session records, such as
`.codex/sessions/2026/x.jsonl`. A review never transfers to the same filename
in another store. The `session_private_media_offload`
section uses the same policy keys as media with `retention_days` set to 60.
Keep unreviewed, private or unsanitized conversations local. A bucket lifecycle
clock starts at upload. Soft deletion may retain objects beyond that clock.

For a Mac operator opting into critical texts, install `scripts/incident_text.py`
as the private executable `text-sender` under the disk state directory. Store
the verified numeric self-chat row in `text-chat-id` there. A Linux host can
forward the JSON request on stdin over its authenticated SSH connection to
the same Mac executable. Confirm the outgoing message identifier and delivery
flag. The adapter checks for a previous message with the incident key before
sending. Missing acknowledgment stays pending. Mute with
`~/.disk-usage-alert.silenced`. The dedicated sender receives text alerts
at 90 percent and recovery notices. The existing general incident adapter
takes precedence when configured.

## Reading hourly expiry holds

`managed-evidence` means the producer left a hold. During a complete
default review refresh, Disk Magician can retire its own hold after the configured backup window
for an exited producer with a matching evidence lease and a terminal
`producer_failed` or `handoff_required` receipt. The lease, journal and
newest content must all be old. Open files, active reviews, missing receipts
and uncertain identities keep the hold. An explicit manual hold remains
independent. Inspect `released_run_holds` in the refresh receipt.
The refresh deletes no payload. The next sweep still requires verified recovery.

Use `DISKM_RECORD_FILE` for a producer's protected JSONL records from the
start. It sits beside the run on Scratch and counts toward the same budget.
Use `DISKM_BUILD_ROOT` for disposable outputs. Cargo defaults to its `target/`.
For build jobs this is `OUTPUT_ROOT`. Evidence jobs get two leases under one
reservation. Keep only final evidence in `OUTPUT_ROOT` and source in GitHub.
The build finishes when the producer exits, even if evidence publication fails.
It remains subject to whole-build cleanup, the age floor and all usual holds.
Only the evidence side goes through the reviewed archive inventory.
 A protected file inside an
existing run continues to protect that entire run. Use the separate
`DISKM_BROWSER_PROFILE_DIR` for isolated browser state. The cleaner preserves
the entire private profile, including before database creation. Producers
must opt into these paths. The profile and record are charged to the same
budget as the output tree.

The same hourly sweep includes the current user's Trash on the registered
Scratch volume. It checks each item directly under `.Trashes/<uid>` and
`.Trash-<uid>/files`, including hidden payloads. It leaves personal Trash on
other volumes, the Trash containers and other users' files alone. A link is
removed as a link, without traversing its target. Trashed repositories are
never pushed. Both the item's status change time and newest file content must
precede the cutoff. Moving old content to Trash therefore starts a new grace
period. Open files, live working directories and evidence holds still apply.

When the original path is lost, a plain text file can be a session record.
For macOS Trash and Linux payloads without a restore record, the newest
regular file must also predate `SESSION_STORE_FLOOR_DAYS`. Empty directories
and links still use the ordinary floor. Ambiguous Linux records stay held.

On Linux the sweep retains `.Trash-<uid>/info/*.trashinfo` while a matching
payload exists. A later pass can reclaim old orphan metadata. If another
transaction is still staged the cleaner defers metadata removal, so restoring
an interrupted payload retains its original location. Look for
`trash-changed` and `trash-metadata` in the expired-sweep report.

In `diskm scratch-sweep --expired` previews and apply receipts, read
`report.blocked_gib_by_reason` for the observed regular-file allocation in held units
grouped by final reason. `blocked_bytes_by_reason` gives the underlying bytes.
Totals include units omitted from capped detail lists. An open file found
during apply replaces the initial eligibility decision. Incomplete scans
can undercount. This excludes directory and symlink allocation. Shared blocks can reduce actual recovery.

For a blocked recording, check the reported holder PIDs with `ps` and
`lsof`, then confirm its owner and tmux pane before acting. A missing
pane alone does not establish abandonment.

Alert silence must be time-limited and must never suppress `pressure_unresolved` or
CRITICAL guardian failures. Mac alert silence has been active since 2026-07-14; only
Jeffrey can decide to unmute it.

## Standing agent session-store retention

The accepted redesign requires ordinary conversation history to remain local
for 30 days. At expiry, remove an eligible local file after successful private
backup verification in that pass. GCS keeps it for 60 days from upload. Verify the generation-pinned readback and recovery receipt before relying on the archive. Preserve active sessions, unsupported formats,
and any file whose recovery check fails.

Under the 2026-12-03 standing operator rule (floor lowered on 2026-12-24), `diskm session-prune` manages aged transcript files inside the six explicit agent session roots under `$HOME`: `.codex/sessions`, `.codex/sessions_archive`, `.claude/projects`, `.gemini/antigravity-cli/brain`, `.hermes/sessions`, and `.pi/agent/sessions`.

- Use `diskm session-prune` for a read-only preview. Scheduled Mac (`launchd`) and Linux (`systemd`) jobs call `diskm session-prune --clean` on the `SESSION_PRUNE_INTERVAL` cadence.
- For ordinary session files, only regular files strictly older than `SESSION_STORE_FLOOR_DAYS` (defined in `rust/src/time_windows.rs`) are eligible. `--min-days` may only raise the retention floor above `SESSION_STORE_FLOOR_DAYS`; lower values are rejected with exit code `2`.
- `evidence-holds.json` keeps any file it covers.
- The default run applies `GEMINI_ARTIFACT_FLOOR_DAYS` to individual generated files strictly older than that floor under `~/.gemini/antigravity-cli/brain/<UUID>/.system_generated/`. The exact formats are `steps/<n>/output.txt`, `tasks/task-<n>.log`, and `logs/media/step_<n>_media_<n>.jpg` or `.png`, with decimal indices. An explicit `--min-days` disables the shorter window. Transcripts, JSONL chunks, scratch files, arbitrary images and other stores retain the session floor.
- Conversation files within `SESSION_STORE_FLOOR_DAYS`, Claude auto-memory (`*/memory/*` and `MEMORY.md`), SQLite/database files (`*.sqlite*`, `*.db*`), `~/.codex/state*.sqlite`, `~/.codex/log`, `~/.gemini/antigravity-cli/conversations`, config files (`settings.json`, `settings.local.json`, `.gitignore`), symlinks, and cross-device or non-user-owned entries are always preserved.
- Removals are logged to the canonical deletion log and recorded as a terminal receipt under `receipts/session-prune/`.

## Investigation methodology

Use direct read-only `df -kP`, bounded `du`/`find` and `lsof` measurements.
Read existing state and historical records through Git; the native ledger
reader is the existing report in the host state repository. Do not use retired scan,
status, history, frontier, preview, growth, cleanup-health, scratch-index,
search, manifest, qualify, target-apply, or large-files commands. Report
incomplete coverage and distinguish current observations from history.

## Scheduled host free space

The 20-minute pressure job requests the existing expiry sweep at 70% occupancy
or below 200 GiB available on Mac Data or Linux root. Hourly expiry still runs
regardless of capacity. The free-space goal cannot veto a build, pause a writer,
send an alert or release a hold. Admission keeps the 10 GiB reserve after
outstanding reservations and the full requested budget on every affected pool.

Read `postcondition.host_goal` in scheduled Scratch sweep receipts. Compare
`before_bytes` and `after_bytes` with host `df -kP` availability multiplied by
1024. `net_bytes` includes concurrent writes and can be negative. `deficit_bytes`
is the remaining gap to `target_bytes`. Missing readings yield null. Never add
Scratch free space to the host figure. Freeing loop-mounted files may leave
the backing image allocated.

Competing sweeps leave the lock holder running and wait for the next tick.
After a scan deadline, `scratch-resume.json` in the private state directory
can nominate a new starting point for the next full scheduled directory scan.
It contains a JSON path string or null after a complete pass. Discovery and
all safety checks repeat. A stale hint is harmless, including after rollback.
A single slow tree may remain incomplete. Check deferred entries in the receipt.

## Managed growth and automatic evidence recovery

The 200 GiB goal is a cleanup trigger. Each managed launch reserves its full
budget. During execution and at exit the supervisor counts allocated file
blocks once per device and inode across the root, profile and record. Sparse
holes cost no blocks. A link outside the tree can contribute a full charge
but earns no reservation credit. APFS clones may share charged blocks. The
logical evidence handoff threshold is independent. A sampled limit permits
overshoot between scans. After exit the budget ends. Never reuse a terminated
job's target directory for a new writer.

A Battler producer can give a separate job its own output and target paths.

```sh
diskm run --repo "$PWD" --purpose battler-render --kind build --budget-bytes 6442450944 -- \
  sh -c 'cargo build --target-dir "$OUTPUT_ROOT/target"'
```

For a finished, reviewed evidence payload use the following form. Repeat the
file option for every sanitized file. The owner grants whole-run release only
after verified private recovery. Ordinary `--publish-sanitized` stays publish-only.

```sh
diskm run --repo "$PWD" --purpose recovery-probe --kind evidence --budget-bytes 1048576 \
  --archive-and-release-sanitized check.txt -- \
  sh -c 'printf "synthetic example" > "$OUTPUT_ROOT/check.txt"'
```

The native launcher creates an inventory and SHA acknowledgement in
`~/.disk_magician_state/owner-clearances/` keyed by the lease bundle ID. The
separate `archive-<bundle-id>.json` receipt lists each generation-pinned URI
and SHA-256. Uploads require the configured private media policy and its
reviewed audience. A retry checks the deterministic object before creating
another. Read back a pinned URI using `gcloud storage cat "$uri"` and compare
the SHA-256 to the receipt. Seven-day recovery starts at upload time.

For existing finished evidence, the owner can install a complete reviewed
handoff as `<bundle-id>.json` next to its matching private SHA acknowledgement.
Never edit an approved file. The timer rechecks lease completion, holds, age,
open use and recovery, including after staging. It retains uncertain runs.
Use the existing explicit handoff procedure for build and mixed inventories.
An empty single-link regular .git cache marker counts as a file. Other Git
markers and repositories retain their protections.

Scheduled sweeps wait on contention within the original deadline. Manual
requests return immediately. A timeout preserves the checkpoint. Hourly
maintenance converts closed historical Scratch sweep JSON to adjacent gzip
when smaller. It keeps the latest receipt, active resume state and underlying
ledger. List both .json and .json.gz, use `gzip -dc FILE.json.gz` to read
compressed records, and check the conversion digest in the deletion log.
Existing readers that hardcode the old filename must check the .gz suffix too.

## Native cleaner boundaries

The [two-layer policy](../AGENTS.md#two-layers-for-operator-directed-cleanup)
governs operator choices. The deployed mechanisms differ in these ways.

- Directory expiry evaluates direct children of registered Scratch and shared
  containers, per-run roots and per-user Trash entries. Container defaults
  include `tmp`, `worldarchitect.ai`, its `unknown` directory, `mirrors`,
  `evidence` and `evidence/worldai2d`. Register each intermediate container.
  Preserve Trash containers, other users, restore metadata, timestamps and
  session retention protections. Never push discarded repositories.
- The current expired sweep can remove a stale directory as a unit. Do not
  apply that mode to mixed evidence. Completed builds have additional
  finish, activity, ownership and protected-descendant checks. Use
  `--outputs` only for registered independent media.
- Held directories are excluded from automatic offload. Private handoff
  requires explicit per-file review as described above.
- Every released worktree uses the shared content floor. Explicit higher
  floors apply to all worktrees. Retain open files, owners, holds and locks.
- Worktree clean mode preserves dirty checkouts. An explicit `--push-only`
  can archive a sparse working copy and its staged parent without removing it.
  `WORKTREE_APPROVED=1` enables the archive apply path, without overriding
  the user's scope, recency or GitHub requirements. Sparse checkout is a
  separate operation. Preview exact exclusions and verify all consumers
  before changing the files available in an active checkout.
- The quiet owner launcher can report timer status without starting a sweep.
  Verify the actual scheduler, executable path, run time, trigger and receipt.
  A machine can have fresh capacity samples but no directory history.

## Cross-repo authority: dir switching is ALWAYS allowed from this repo

This repo's purpose is machine-wide disk maintenance — its work routinely
requires reading and fixing OTHER repos and system locations (`user_scope`
sweeper scripts, `~/.disk_magician_backup` snapshot history, launchd plists,
`~/Library/LaunchAgents`, other project trees being measured or cleaned).

**Standing authorization (user directive 2026-07-11):** sessions rooted here
do NOT need `APPROVE DIR SWITCH` to edit, commit, or push in other repos when
the work is disk-maintenance scoped (fixing a sweeper that lives elsewhere,
committing snapshot history, installing/repairing launchd jobs). All other
global safety rules still apply unchanged: never-delete list, force-push
approval, merge gates and worktree approvals.

## Optional lossless compression and partial clones (2026-12-28)

Compression and partial clones are reclaim techniques, not deletion rules. They keep
every file they touch and never override the session-store or Never-delete rules below.

- **Idle session logs.** On macOS, `afsctool` is the compression tool. `ditto` needs
  `--noclone` and skips files over 20 MB, so larger files need `afsctool`. Compression
  is optional. Check that the file is closed and that it reads back unchanged before
  and after. Never remove a log as a side effect of compressing it.
- **Duplicate checkouts and clones.** A partial clone (`git clone --filter=blob:none`)
  can replace a duplicate full checkout. Remove the full copy only after the same
  verify-before-delete proof as worktree removal: every commit is on `origin`, ignored
  files, LFS objects and local refs are accounted for, and the partial clone has been
  verified. Push failures block removal.

## Never-delete list (hard)

`~/.codex/state*.sqlite`, `~/.codex/log`, `~/.gemini/antigravity-cli/conversations`,
Claude auto-memory (`*/memory/*` and `MEMORY.md`), `*.sqlite*`/`*.db*`, and any
conversation file within `SESSION_STORE_FLOOR_DAYS`. Only the enumerated Gemini generated artifacts above use the shorter window. Regular session files strictly
older than `SESSION_STORE_FLOOR_DAYS` inside the six explicit roots are handled only
by the standing `diskm session-prune --clean` rule (operator decision 2026-12-03).
`evidence-holds.json` keeps any file it covers.
`~/project_worldai_2d/.git/worldai-assets` is protected shared assets and must never be cleaned. Manual preserves are written to `evidence-holds.json` with a `manual:` prefix.
Route ALL deletions through this repo's scripts/native commands so their mtime and
safety filters apply — no hand-`rm` of session/worktree state.

## Mutable state-root symlinks (hard)

Never replace a tool-owned mutable state root (for example `.gemini`, `.claude`,
or `.codex`) with a whole-directory symlink to another live state root. Dedup
only immutable leaves or explicit caches. Any exception must fail closed unless
it proves source and destination resolve to distinct physical paths and has an
integration test that runs the downstream writer/materializer, verifies the
canonical root is unchanged, and rejects self-referential links. A dry-run or
isolated dedup test alone is insufficient because the destructive behavior can
occur only when a second tool later writes through the alias.
## Strict ban on ad-hoc cleanup scripts (hard)

Do not write or run ad-hoc cleanup scripts. Use the canonical `diskm` cleaner so its ownership, content-age, preservation and deletion-log checks apply.

## Content age and worktree activity

The worktree floor is
derived from the content floor in [time_windows.rs](../rust/src/time_windows.rs).
Use meaningful content changes, excluding Git metadata. Do not confuse the
history window, worktree scheduler interval or Gemini retention with cleanup
age. Keep any longer applicable retention and existing owner safeguards.
Superseded shell-script defaults are available in Git history.

## Machine-specific state repo — where the ledger lives (read this first in any disk investigation)

Every machine keeps its own **git repo** of measured state. It is separate from this
code repo, has its own remote (`jleechanorg/disk-magician-state-<host>`), and is the
only place the per-host ledger, snapshots and config copy exist.

| | |
|---|---|
| Find it | Read the existing state repository and its Git history; inspect snapshots directly. |
| State selection | Resolve the host state directory from its installed configuration and verify the directory before querying it |
| Linux (XDG default) | `$XDG_STATE_HOME/disk-magician` → `~/.local/state/disk-magician` |
| Mac (grandfathered) | `~/.disk_magician_backup` |
| Identity | `MACHINE` (hostname, created, tool) at the repo root |
| Remote lifecycle | `diskm state remote <url>` (set), `diskm state push` (publish) |

Precedence (design: `roadmap/2026-07-21-generic-split-state-repo-design.md`):
`DISK_MAGICIAN_STATE_REPO` env → `state_repo_path` key in the winning config →
XDG default.

### What diskm reads from it

| Source | Native reader | Meaning |
| --- | --- | --- |
| `reclaim/known-reclaim-dirs.md` | Read the existing file and Git history | Existing report only. Check generation date and completion footer. |
| `snapshots/disk_snapshot.json` | Existing snapshot file and its Git history | Capacity samples. No directory attribution. |
| `ledger/topdown-5g.json` | Existing ledger file and its Git history | Historical directory observations only. |
| `config/config.json` | Config chain fallback | A copy, not a reliable edit target. |

Capacity snapshots do not provide directory attribution. Report missing
historical evidence and measure current roots directly. Never label a capacity
delta as directory growth.

Historical directory records are read from the existing state repository and
its Git history. Do not generate replacement history through retired native
commands. Capacity snapshots remain separate from directory attribution.

### Configuration resolution

See [the native resolver](../rust/src/volume_config.rs). An explicit
`DISK_MAGICIAN_CONFIG` takes precedence. Otherwise check the user config,
the selected state repository’s `config/config.json` and the packaged defaults.
A user file containing only state or snapshot settings can point to the
state repository. Preserve existing host configuration and historical copies.

**Skill (single source of truth):** `~/.claude/skills/fix-completion-deploy/SKILL.md` — durable fix promotion, origin-main verification, tracked templates, and deployed-revision proof.

Verify the loaded jobs and last successful receipts on each host. The native
snapshot collector records capacity only. A separate complete inventory is
required for directory history. Do not assume a nightly frontier collector
exists because a legacy template mentions it.

The native deployment entry point is `scripts/deploy_native.sh`. Once code
lands on `origin/main`, deploy and verify that exact revision on both Mac and
`jeff-ubuntu` with `scripts/deploy_native.sh --budget-bytes BYTES`. Verify the
installed binary and scheduled receipts before claiming production behavior.

## Code landing and review

Land changes directly on `origin/main` only after the exact expected head has
passed its tests and two independent reviewers approve the same diff. Push a
normal fast-forward with an expected-head check; never force push. If the
remote head changes, refresh and re-run the relevant checks and reviews before
retrying. There is no stage-title or label ceremony. Deployment follows code
landing and is verified on both hosts as described above.

## Identify the owning unit before considering age

Follow the [atomic cleanup policy](../AGENTS.md#two-layers-for-operator-directed-cleanup).
Measure every relevant child, including stale content in a live build. Only
independent loose outputs expire individually. Qualify entire builds and
worktrees using their newest meaningful content. A held child keeps the unit.
See the [attribution procedure](../skills/disk-root-cause/SKILL.md) for coverage.

### Recovery decisions for both hosts

Jeffrey reaffirmed these choices on December 30, 2026. Aim for 200 GiB free
on Mac Data and another 200 GiB on Linux root. Measure each with `df -kP`.
Scratch shares backing storage with the host. Never add the two readings.
Keep the disk ledger, exact removal receipts and prior usage history.

- **Code goes to GitHub.** Before removing a repository, worktree or unique
  source in a mixed run, preserve the required code on the intended GitHub
  remote. Use a new branch when necessary. Verify the remote commit and
  recoverability of dirty or untracked work, ignored source, local refs,
  submodules and LFS objects. Keep the local unit if anything is missing.
  Neither age beyond 48 hours nor a GCS archive replaces GitHub proof.
- **Evidence goes to private GCS for seven days from upload.** Prefer offload
  before local cleanup, including for older media. Review and sanitize the
  payload, check privacy and the seven-day lifecycle rule, then verify a
  generation-pinned readback against size and SHA-256. Save the receipt.
  Reuse an existing verified copy if it covers the exact material. Keep
  evidence locally if recovery cannot be verified. This decision does not
  change existing objects or the separate 30-day local and 60-day GCS
  conversation policy.
- **Clean whole units.** Apply the configured age settings to newest meaningful
  content. Remove independent loose files individually. Keep active work,
  open files, protected data and explicit holds. A low-space alert
  or an owner saying a build is reproducible does not waive the age floor.

Verify the installed revision and the recovery receipt. File age alone never
proves recovery. Resolve cleaner refusals on the exact
item through a supported path; do not widen scope or bypass holds.

### Expired Scratch content: directory and file rules

`diskm scratch-sweep --expired --clean` (job `scratch-expired`; interval and
deadline are `EXPIRED_SWEEP_INTERVAL` and `EXPIRED_SWEEP_DEADLINE` in
`rust/src/time_windows.rs`) applies the whole-directory rule to direct children
of registered Scratch, each run
under `runs/<date>/<repo>/<run>` (operator decision 2026-11-22), and direct
children of the shared umbrella containers `tmp/` and `worldarchitect.ai/`
(operator decision 2026-11-26; the umbrella directories themselves stay):

- **Folder rule.** A candidate whose newest meaningful content (the newest
  regular-file mtime strictly under it, excluding `.git` contents) is past the
  content floor is removed **whole**, even
  when it holds old files beside newer ones. After the directory pass, the
  scheduled sweep runs the individual-output pass only on recognized
  files in registered independent media directories. Those files are judged by their own content
  age and ordered largest first, even if siblings are recent or protected.
  Parent holds cover their subtrees. A sibling-only hold does not hide another
  eligible file. For diagnostics, preview with
  `diskm scratch-sweep --outputs --path ABSOLUTE_FILE`.
  Ctime and directory times are
  change detection, not age: a candidate with any timestamp at or after the
  start of its walk is not eligible, staging re-walks it and defers it unless
  every entry's path, inode, mtime, ctime and size match the plan (so a
  hardlink rewritten mid-walk or a restored mtime defers it), and the staged
  and recovery checks still compare them with the persisted intent. Content is judged only from a complete walk; any
  unreadable path, device crossing or deadline defers the candidate and all its
  ancestors.
- **Completed builds.** For registered build runs, the hourly sweep uses
  `COMPLETED_BUILD_HOURS` after both verified completion (or `abandoned` finish
  with an exited owner)
  and the last content change. Only a live (completed-only, macOS) or exited owner qualifies. The cleaner rechecks the
  receipt at staging, checks open files and working directories, and honors
  evidence holds. Linux requires an exited owner. An explicit stricter `--min-hours` wins. Allocate backups
  as evidence. Runs with Git metadata, protected files, or `backup` or `archive` in their bundle ID retain
  ordinary protection, as do evidence runs and live abandoned runs.
- **Protected descendants.** A protected descendant blocks removal of every
  ancestor up to the Scratch root and is an opaque, indivisible subtree: any
  path equal to, inside or containing an `evidence-holds.json` entry (active
  open reviews regardless of update time, plus manual holds), protected data,
  repositories, unfinished builds and live or unknown owners. Unreadable
  paths defer their own candidate without blocking unrelated candidates.
  Evidence stays local until a verified handoff or the private seven-day
  independent output pass succeeds. The 48-hour hold refresh does not
  waive this requirement.
- Removal is staged (`<root>/.diskm-expired/`), rechecked for open files,
  holds, leases and recent changes, then restored on doubt. Interrupted
  stages recover on the next run. Ordinary expiry leaves Git directories,
  linked worktrees and bare repositories in place. Use `diskm worktree-archive`
  for GitHub verification and whole-worktree removal.
- The native cleaner reads no machine-local safety config; protection is the
  verified registered-root scope plus the holds above.
- **Accepted residual risks** (operator, 2026-11-22, updated 2026-12-24):
  (a) a repository outside Scratch or inside an unreadable directory that
  borrows objects from a Scratch clone (`git clone --shared` or manual
  alternates).

### The measurement rule — measure every file, 100 MiB stop floor (hard)

**Never stop measuring at directory granularity.** A directory's aggregate — the
newest file anywhere beneath it, or one `du` total — is not a valid answer to
"how big is this" or "how old is this": one fresh child shelters stale siblings,
and one stale child hides a live one. The tree above is the counter-example, not
a hypothetical: reported as a directory, `Scratch/worldai_frontend/build` was
35 GiB and "0 h old"; measured as files, 23.7 GiB of that same tree was 39-41 h
old while 7 GiB was live.

For a complete measurement, the threshold is exactly 100 MiB (104857600 bytes); the only size-based directory stop is a real
directory strictly smaller than 100 MiB. A file is an indivisible leaf at any
size. No larger-size exception applies.

- A directory smaller than 100 MiB MAY be reported and aged as one unit on its
  own newest-file age.
- A directory at or above 100 MiB, including exactly 100 MiB, MUST be itemised
  into children. Recurse each real child directory by the same test until every
  measured directory leaf is strictly under 100 MiB or every remaining leaf is
  an individual file. A du total, bare child list, or parent size is not an
  itemisation.
- Never follow symlinks. Report each link itself as a link leaf; do not count
  or age its target.
- Git directories, source trees, and session trees are not exempt from read-only
  size measurement. Measurement does not grant deletion eligibility: Git
  contents, dirty or unpushed worktrees, active leases, live working
  directories, secrets, and other C14 keeps remain ineligible even when their
  sizes are measured.
- If an access error, identity boundary, mount boundary, deadline, or depth limit
  prevents descent through a real directory at or above 100 MiB, name the exact
  path on the unfinished frontier and mark coverage incomplete. Never report
  it as a completed opaque leaf or claim its size class was proven.
- The age rule applies only after measurement reaches a file or directory
  strictly under 100 MiB. A 35 GiB directory never gets an age.

Every reported size states its method and its threshold:

- Say whether the figure is **file-summed** (summed file sizes measured inside)
  or **directory-aggregate** (a filesystem or `du` total, an apparent size, a
  parent's number), and name the threshold it was measured to, e.g. "file-summed,
  itemised to 100 MiB".
- A directory-aggregate figure is a place to descend from, never evidence of
  age, staleness, or reclaimability. Any grouped display must retain its
  itemised leaf rows and cannot stand in for measurement.

**Never claim "nothing to reclaim" from a directory-level scan.** That claim
requires the opposite proof: name the largest individual files you examined,
with sizes, and the threshold you measured them to. "The directories are fresh"
or "the tree is 0 h old" is not that proof — it is the aggregate this section
exists to forbid.

## Operational checks

- Compare the job’s executable path with the deployment receipt. A job
  pointing at an old checkout will continue to run that version.
- Temporary directories may contain mounts from other hosts. Check each
  mount boundary. Never recursively clear a shared temporary root.
- Preserve the Mac history branch `archive/pre-reset-20260711` and the
  host’s [existing ledger](known-reclaim-dirs.md). Check the last seven days
  of deletion logs alongside current allocation. Avoid counting symlink
  aliases of the same store more than once.
- Verify each removal against its canonical log entry and receipt. Compare
  actual free space independently. See [the recovery example](recovery-2026-12-28.md).

## Machine-local safety guidelines (safety.local.json)

Before manual cleanup inspect machine-specific rules in the repository
or `~/.config/disk-magician/` and the relevant [machine findings](../findings_wiki/).
Honor never-delete rules, protected live paths, pending decisions and age
limits. The [local template](../safety.local.json.template) documents the
format. Native expiry does not load this file. Apply local restrictions
when selecting exact candidates and retain any path with uncertain ownership.
Keep machine-specific findings private and separate from code changes.

## Git temporary packs

Run `diskm git-temp-packs --repo /absolute/checkout` for a read-only
inventory. Use the main checkout, with an ordinary local Git object store.
The report includes only single-link, stale, closed files recognized by Git
as garbage with a six-character temporary pack suffix and a PACK header.
The age threshold is CONTENT_FLOOR_HOURS. This command never prunes Git
objects or removes published packs, indexes, refs or working files.

For an authorized cleanup, run
`python3 scripts/git_pack_maintenance.py --diskm /absolute/path/to/diskm --repo /absolute/checkout --clean`.
Omit `--clean` to prepare the backup only. The helper requires Git, Python
3.9+, zstd and registered Scratch. It serializes maintenance per repository,
writes a private `packs.tar.zst` to a fresh run and verifies all decompressed
SHA-256 values before submitting the name-to-digest JSON manifest to diskm.
Treat the archive as private source material. Recovery is available only until
the normal Scratch expiry. Decompress with `zstd -dc --long=29` into a tar
reader in a separate recovery directory. Keep the manifest with the archive.

The low-level `--clean --backup-manifest PATH` interface trusts the caller to
have verified that backup. It rechecks Git's classification, content hash,
age, file identity and open handles. Each attempted removal records a prepare
line with its stage name followed by a remove line on success. If interrupted,
inspect the named stage and the backup before retrying. Measure free space
with df because the backup also consumes space. Review any changed or skipped
files before reporting completion.

On macOS the opt-in launchd template uses CLEANUP_HEALTH_INTERVAL. Render it
with scripts/render_template.py, setting REPO to the trusted installed helper
root and GIT_REPO to the single authorized checkout. Check that the stable
binary supports this command and that the launchd PATH includes zstd. Install
one job for that checkout only. Boot out its exact label to disable it.


### Producer checks

Every managed child receives `DISKM_RECORD_FILE` and
`DISKM_BROWSER_PROFILE_DIR`. Direct headless Chromium launches without a
user-data directory get the assigned profile. Wrappers must explicitly pass
that directory. The deployment writer records the revision, binary hash and
time in its own JSONL sibling. The browser exercise uses both paths.

Inspect the finished receipt’s `channels` for nonempty `record` and
`profile` siblings. `misplaced_record` flags JSONL under disposable output
and `misplaced_profile` flags common Chromium Default profile files there.
These are observations at completion. An empty channel does not prove a
producer needed it. A missing measurement is unknown. Existing mixed runs
stay whole and retain the usual protections.
