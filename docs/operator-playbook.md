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

## Agent Scratch placement (Mac and Linux) — optional quota-bounded Scratch volume

Single source of truth: `.agents/skills/scratch-space/SKILL.md` (`~/.claude/skills/scratch-space/SKILL.md`).
For disposable build output, test fixtures, ad-hoc helper files, and evidence on both macOS and Linux, resolve paths through `diskm` and standard scratch environment variables:
- **Repo build & evidence directories**: Allocate via `diskm scratch-new <repo-path> <purpose> --kind build` (or `--kind evidence`).
- **Ad-hoc helper files, logs & ephemeral scripts**: Resolve via `diskm scratch-dir [subpath]` (or `~/.claude/skills/scratch-space/scripts/scratch-dir.sh [subpath]`).
- **Default environment variables**: Pre-exported in shells and agent environments: `DISKM_SCRATCH` (host Scratch volume root), `CLAUDE_CODE_TMPDIR` (`${DISKM_SCRATCH}/tmp`), `PYTEST_DEBUG_TEMPROOT`, and `BASH_ENV`.
- **Dedicated Scratch volumes**:
  - **macOS**: `/Volumes/diskm-scratch` (APFS quota-bounded volume, default/recommended 200 GiB).
  - **Linux**: `~/Scratch` / `/home/<user>/Scratch` (sparse `ext4` quota-bounded volume mounted via `fuse2fs` or `native` loop mount, default/recommended 200 GiB).

Before allocation, `diskm` checks `diskm volume path scratch` (using `~/.config/disk-magician/config.json`
by default or `DISK_MAGICIAN_CONFIG`), falling back to `/tmp/<repo>/...` when no
Scratch volume is provisioned. Let `scratch-new` perform admission and register
the producer lease; add `--owner-pid PID` for the actual long-lived producer when
needed. Consumers and detached children must retain their own existing producer
leases.

Users and operators setting up a workstation or CI host are encouraged to
optionally partition/provision a dedicated Scratch volume via
`diskm setup --scratch [--quota-gb 200]` (or interactively during `diskm setup`).
On a fresh Linux host, run `sudo scripts/install_linux_scratch.sh` to create the
sparse `ext4` image, register it for native `diskm`, and install the `/etc/fstab`
entry with `discard` enabled so deleted Scratch blocks return to host `/`
automatically without manual `sudo fstrim`.
This isolates disposable agent and CI artifacts so they cannot exhaust host free
space. The automatic Scratch quota defaults trigger at 70% usage and aim for
50%. Conservative cleanup and safety holds can leave usage above the target.
Automatic pruning preserves the 64 MiB `.diskm-ballast` emergency reserve,
default content-floor recency, live-PID, and active-lease protections.

Use the returned artifact directory rather than inventing paths under
`/Volumes/diskm-scratch` or `~/Scratch`. A registered but unavailable, full or
mismatched volume refuses new work; report that result without writing beneath an
unmounted mountpoint or silently routing the same request to host temp. This opt-in
is the exception to the general `/tmp` scratch-location rule, not an exception to
admission, lease, identity or deletion safety.

Git worktrees still use `~/.worktrees` through `diskm worktree-new`; tool profiles,
transcripts, credentials and mutable state stay in their existing homes. Durable
human-readable reports stay in `~/roadmap`; publish evidence that must survive
reclaim through the established evidence path. Do not remap global `TMPDIR`,
replace `/tmp`, move existing user data or treat Scratch as durable storage.

### Find a Scratch creator

Use `diskm scratch-lease PATH` to look up the original allocation after a
terminal closes. For example, in a repository on a host with registered Scratch,
run these commands from a long-lived shell.

```bash
run=$(DISKM_CREATOR=build-worker diskm scratch-new "$PWD" compile --kind build --owner-pid "$$")
diskm scratch-lease "$run"
shared=$(DISKM_CREATOR=review-worker diskm scratch-dir "review-$$/notes")
diskm scratch-lease "$shared"
```

The first lookup shows `lease.creator`. The owner PID still governs lease
liveness. The second shows `creator`, `attribution: unverified` and `lease: null`.
A swap between creating and opening a directory can associate the caller
with a replacement. Check that field before
assuming a successful lookup means the directory has a lease. Reopening a
shared directory keeps the original creator. Direct `mkdir` bypasses this
recording. Older leases can lack a creator.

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

## Independent media and verified private handoff

Treat worktrees and build runs as whole units. Configure only directories
containing disposable independent captures in `scratch_independent_media_roots`.
Use relative Scratch paths outside `runs`. The normal age pass can remove
eligible old files in these roots without a backup. For ordinary Scratch
file sweeps, a shorter `--min-hours` cannot lower `CONTENT_FLOOR_HOURS`.
Preview and apply both honor longer windows. A native build renamed into
a media root still belongs to its lease and stays whole. Interrupted scans
resume within each root. Changing the media roots invalidates the queue.

Never register shared
workspace, source, profile or mixed-use directories. Register only closed
handoff directories. Any producer that might resume must publish its covering
lease under the state directory's `evidence-holds.lock` before entering or
opening the directory. Native lease publishers take this same exclusive lock.
Keep directories with uncoordinated writers out of the configured roots.

For younger captures, the scheduled unscoped `scratch-sweep --expired --clean`
checks the Scratch pressure threshold. Add this optional section to the same
machine configuration only for reviewed and sanitized files. This example
authorizes no uploads until reviewed paths and hashes are supplied.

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
with no conflicting or unverified restrictions. Set `durable` only for an
explicitly authorized durable destination without applicable Delete rules.
The job uses fresh create-only objects and checks generation-pinned downloads.
If pressure clears during transfer, the original stays local. Each private
attempt records `private-upload.json` beside its manifest before removal.
Recovery can restore interrupted files. Retrying private removal requires
new upload proof. The staged file must still match the reviewed digest.

Worktree removal requires matching push and fetch destinations and a separate
GitHub API ref check. Ignored files that tools recreate (`REBUILDABLE` in
`rust/src/worktree_hygiene.rs`, such as `node_modules`, `target` and
`__pycache__`) do not block removal unless their directory also holds tracked
files. Godot `.uid` files never block it. Any other ignored file, and Godot's
`export_credentials.cfg`, keeps the checkout local. LFS objects stay in the
shared `.git` after removal. Inspect `private_media` and `outputs` separately. No configuration
means no private upload.
A scoped preview with `--outputs --path ABSOLUTE_FILE` does not contact GCS.

### Operator-approved early build release

Only on live operator approval for the exact paths, use
`diskm scratch-sweep --expired --path "$run" --release-build "DELETION APPROVED"`
and inspect the preview before adding `--clean`. This waives age for an
exited producer's finished native build only. The receipt records the approval.
It does not release evidence, active builds, archives or protected files.
When rustc generates a filename containing `.db` in its hash, early release
also requires a regular `.rcgu.o` file with a Mach-O object header. Without
that approval the database-name protection stays in effect.

## Lightweight PR Workflow (/prw) — Internal Tool Contract

Because `disk_magician` is an internal host-maintenance tool, it opts into a **lightweight `/prw` contract** (per `~/.claude/skills/pr-workflow-manager/SKILL.md` § "One operational contract"):
- **No multi-stage title/label ceremony**: Do not use `[Stage 1]`..`[Stage 5]` title prefixes or multi-reviewer `/advice`, `/web-advice`, or `/er` quorum waits unless explicitly requested by the user.
- **Required Lightweight `/prw` Gates**:
  1. **Native Build** — Check the locked Cargo build, formatting and lint. Run the resulting CLI help as the smoke check for the Rust framework.
  2. **GitHub Checks** — Require a mergeable exact head and passing `Test and lint` and `Evidence Gate` checks. The native build check exercises the installed command surface through the candidate binary.
  3. **Evidence Gate** — Publish a complete evidence section for the exact claim. Validate it with `node .github/scripts/validate_evidence.js`, supplying the real PR head in `PR_HEAD_SHA` for a production claim.
  4. **Code Standards (`/cs`)**: Run the 4-lane `/cs` check (`Ponytail`, `ZFC`, `ZFC leveling`, `Root-cause-first`) only when a PR adds `>150` production lines.

## Reading hourly expiry holds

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

On Linux, `suspected_orphan_recorders` lists matching cast paths and PIDs
for observed units, including fresh ones, when the recording terminal disappeared and its tmux server confirms the pane
is gone. Missing or inaccessible process evidence can leave the list empty.
Check `recorder_probe` for best-effort Linux results, a partial tmux query, deadline, unavailable procfs or an unsupported platform. No result proves that every process was visible. A hint does not establish abandonment.
Verify the producer and live processes before acting. Disk Magician never
signals a recorder or releases a hold on the strength of this diagnostic.

## Mac home Godot import caches

For legacy Wyrm QA outputs on the Data volume, the optional `home_godot_cache_candidates` array in the active Disk Magician config enrolls exact import directories. Each entry has a `path` ending in the project's `.godot/imported` under `~/scratch/wyrm-*` and a `source_head` containing the full reviewed Git commit. An absent array enrolls no caches. Keep nested `.godot/.godot/imported`, checkout roots, historical replay evidence, recordings, and loose media outside the registry.

Use `diskm home-godot-cache` for a preview. The Mac job calls `diskm home-godot-cache --clean` at `EXPIRED_SWEEP_INTERVAL`. It applies the configured content floor, verifies source and generated files and checks process use before removal. A missing cache may simply mean that the checkout has not been imported again. New disposable QA runs should allocate their output using `diskm scratch-new` on the execution host.

## Reading cleanup health

`diskm cleanup-health [--state-dir DIR] [--root PATH] [--log-dir DIR]` summarizes
the last terminal receipt for every job under `receipts/`, consecutive
non-success streaks, unreadable or truncated receipt counts, stale valid
receipts, freed bytes, blocked GiB by reason and holder PIDs. Three consecutive
non-success runs, a valid receipt older than the staleness window, or an owned
`disk-magician-*.log` over the default 64 MiB limit sets `status: alert` and
exits 75. Unreadable receipts, missing or empty receipt directories, stale or
partial snapshot/ledger coverage, and unreadable log directories appear as
`status: degraded` (or `coverage_warnings` / `log_dir_error`) and exit 0 without
an alert. `diskm rotate-logs --dir DIR --clean` truncates over-limit owned
single-link job logs in place, preserving the inode for open append writers.
The deletion audit log is excluded. The Mac rotation job uses
`CLEANUP_HEALTH_INTERVAL`. Linux health output goes to journald.

Alert silence must be time-limited and must never suppress `pressure_unresolved` or
CRITICAL guardian failures. Mac alert silence has been active since 2026-07-14; only
Jeffrey can decide to unmute it.

## Standing agent session-store retention

Under the 2026-12-03 standing operator rule (floor lowered on 2026-12-24), `diskm session-prune` manages aged transcript files inside the six explicit agent session roots under `$HOME`: `.codex/sessions`, `.codex/sessions_archive`, `.claude/projects`, `.gemini/antigravity-cli/brain`, `.hermes/sessions`, and `.pi/agent/sessions`.

- Use `diskm session-prune` for a read-only preview. Scheduled Mac (`launchd`) and Linux (`systemd`) jobs call `diskm session-prune --clean` on the `SESSION_PRUNE_INTERVAL` cadence.
- For ordinary session files, only regular files strictly older than `SESSION_STORE_FLOOR_DAYS` (defined in `rust/src/time_windows.rs`) are eligible. `--min-days` may only raise the retention floor above `SESSION_STORE_FLOOR_DAYS`; lower values are rejected with exit code `2`.
- `evidence-holds.json` keeps any file it covers.
- The default run applies `GEMINI_ARTIFACT_FLOOR_DAYS` to individual generated files strictly older than that floor under `~/.gemini/antigravity-cli/brain/<UUID>/.system_generated/`. The exact formats are `steps/<n>/output.txt`, `tasks/task-<n>.log`, and `logs/media/step_<n>_media_<n>.jpg` or `.png`, with decimal indices. An explicit `--min-days` disables the shorter window. Transcripts, JSONL chunks, scratch files, arbitrary images and other stores retain the session floor.
- Conversation files within `SESSION_STORE_FLOOR_DAYS`, Claude auto-memory (`*/memory/*` and `MEMORY.md`), SQLite/database files (`*.sqlite*`, `*.db*`), `~/.codex/state*.sqlite`, `~/.codex/log`, `~/.gemini/antigravity-cli/conversations`, config files (`settings.json`, `settings.local.json`, `.gitignore`), symlinks, and cross-device or non-user-owned entries are always preserved.
- Removals are logged to the canonical deletion log and recorded as a terminal receipt under `receipts/session-prune/`.

## Investigation methodology — fleet, existing ledger, floor/buckets, bounded audit

Check the host schedule and receipts before attributing a missed cleanup.
Use `diskm reclaim-ledger --read-existing` only for optional historical context. Missing, stale or partial
reports are a measurement gap. Never extrapolate old directory sizes to today.
Use [the history commands](../.agents/skills/diskm/SKILL.md) with the actual
state repository. Report the lowest observed used bytes across seven and
thirty days separately, including sample count and coverage. A sampled low
can be transient. Subtract it from current used bytes on the same filesystem.
This is neither a cleanup target nor a measure of safe deletions.

Use non-overlapping bucket deltas only with comparable complete inventories.
Otherwise inspect current roots directly, including children of mixed-age
directories and recent deletion-log entries. Measure file allocation, age,
hard links, open files, working directories and producer leases. Check mount
boundaries, APFS volume sharing, Linux loop backing and concurrent growth.
Preserve hidden infrastructure, shared caches and unknown writers. Check CPU,
memory and I/O before deep scans. Time-box each walk and name inaccessible,
timed-out and unexamined roots. Only a complete root frontier can support a
new historical directory comparison.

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
- A worktree with no local changes counts as untouched (operator decision
  2026-12-27). Native archival puts its commit on GitHub, then removes it after
  `CLEAN_WORKTREE_FLOOR_HOURS`. Open files, live owners, holds and locks still
  keep it. An explicit `--min-hours` or `--min-days` applies to every worktree.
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
approval, merge gates, `WORKTREE_APPROVED` for young worktrees.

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

Agents MUST NEVER write, execute, or substitute ad-hoc or temporary cleanup scripts (e.g. inline bash in /tmp or python one-liners) to prune worktrees, caches, or user data. ALL worktree cleanup operations MUST use established canonical scripts (`scripts/cleanup_worktrees.sh` or `scripts/worktree_hygiene.sh`) that strictly enforce the default content-floor recency gate. Writing ad-hoc scripts bypasses safety gates and is strictly banned.

## Content age and worktree activity

Check `diskm time-windows` on the execution host. The worktree floor is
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
| Find it | `./disk_magician.sh state status` → prints path, commit count, remote |
| For scripts | `python3 scripts/resolve_state_repo_path.py` (prints the winning path) |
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
| `reclaim/known-reclaim-dirs.md` | `diskm reclaim-ledger --read-existing` | Existing report only. Check generation date. |
| `snapshots/disk_snapshot.json` | `diskm history --state-dir DIR --days 7 --capacity --json` | Capacity samples. No directory attribution. |
| `ledger/topdown-5g.json` | `diskm history --state-dir DIR --days 7 --json` | Comparable complete frontier samples only. |
| `config/config.json` | Config chain fallback | A copy, not a reliable edit target. |

The snapshot job alone cannot refresh the directory ledger. If history says
`no_valid_floor`, report the missing evidence, measure current roots directly
and check for a separate frontier collector. A partial scan is diagnostic
only. Never label an observed capacity delta as directory growth.

For an optional native directory history sample, run `diskm frontier --state-dir <runtime-state-dir>`
without an alternate root, then run the existing `diskm state-commit --repo
<backup-repo> --state-dir <runtime-state-dir>` workflow. Check
`diskm history --state-dir <backup-repo> --days 7 --json` for the observed
span and sample count. Use `--output <diagnostic-report>` for an alternate
root. Partial scans identify the paths they could not measure and cannot
substitute for a complete history sample. The operator runs the frontier
collector explicitly unless a host has a configured collector.

The native frontier measures one filesystem: macOS defaults to
`/System/Volumes/Data`, and Linux defaults to `/`. A child whose metadata
reports a different filesystem is listed in `excluded_mounts` and is not
traversed; these boundaries do not by themselves make the selected filesystem
scan partial. Unreadable directories, metadata failures, enumeration errors,
and deadlines inside the selected filesystem remain gaps and prevent a
complete history sample.


### Trap: the state repo's config copy is overwritten every snapshot

`scripts/snapshot_commit.sh` (`cp "$CFG" "$STATE_DIR/config/config.json"`) refreshes
that copy from the **winning config** on every run. Editing the state-repo copy
therefore silently reverts within two hours (observed 2026-10-22: eight
`monitored_dirs` additions were lost this way).

The winner is chosen by `scripts/resolve_config.py` —
`DISK_MAGICIAN_CONFIG` → `~/.config/disk-magician/config.json` → state repo →
`config.json`/`config.json.template`. **Add monitored directories to the winning
file** (on this host `~/.config/disk-magician/config.json`), and `monitored_dirs` is
the one list the reclaim ledger reports over — the ledger's job is to flag growers
that are missing from it.



**Skill (single source of truth):** `~/.claude/skills/fix-completion-deploy/SKILL.md` — durable fix promotion, origin-main verification, tracked templates, and deployed-revision proof.

1. The retired Python snapshot launchd job (`com.jleechanorg.disk-magician`) ran the
   **uv-tool-packaged copy** at
   `~/.local/share/uv/tools/disk-magician/.../disk_magician/`, built from
   `src/disk_magician/` — NOT the repo root files.
2. Verify the loaded jobs and last successful receipts on each host.
   The native snapshot collector records capacity only. A separate complete
   inventory is required for directory history. Do not assume a nightly
   frontier collector exists because a legacy template mentions it.

Historical Python packaging only, not the native deployment procedure:

After changing root scripts: run `scripts/sync_package_tree.sh` (use
`--check` in review), **bump the version in pyproject.toml** (uv caches
wheels by version), then run `tools/deploy_uv_tool.sh` from a clean checkout
exactly matching `origin/main`. The guard checks both CLI names and package
hashes before atomically publishing `~/.disk_magician_state/deployed.json`.
Verify the deployed tree and scheduled receipts before claiming production behavior
(stale-deploy incident 2026-07-11: v2 code was committed for hours while
production ran v1).

## Reclaim eligibility is per-file, never per-directory (hard)

**A directory's "newest content mtime" is an AGGREGATE, and using it as the
staleness test silently shelters stale data.** Measured 2026-11-03 on Jeff-Ubuntu:
`Scratch/worldai_frontend/build` held **23.7 GiB of 39-41 h old Android build
dirs** (`isolated-b506`, `isolated-cbdcd704`, `isolated-c68b06d`) plus a 6.9 GiB
39 h-old `android-sdk` -- and the entire 35 GiB tree read as **"0 h old"** because
one sibling (`isolated-02ea`) had been written minutes earlier. Consequence: a
35 GiB build root was never eligible no matter which floor or trigger was set,
and the operator's first instinct ("aren't there older files in there?") was
right while the tool said no.

Rules that follow, and that any new reclaim code must obey:

- Evaluate eligibility **per child**, not on a parent aggregate. Enumerate
  artifact-shaped descendants (`scratch_budget_artifact_children`, depth-bounded)
  and judge each on **its own** newest-file age.
- Cleanup candidate discovery may be name-scoped to build outputs, preserve Git
  worktrees, and refuse symlink targets. Those are deletion protections only.
  They do not permit measurement to stop early: read-only measurement must
  descend real Git/source/session directories under the rule below.
- Size reporting must sum **file sizes**, not stop at directory entries: `du` on a
  parent cannot tell you that 23.7 of 35 GiB is stale while 7 GiB is live. The
  measurement rule below is how this is applied and checked.
- Do not special-case directory names in a hardcoded list to reach nested
  content. The previous code had exactly that (`evidence|worldai_frontend|…` plus
  a fixed extra depth) and it still could not reach `build/android-native-*/isolated-*`.
- Tests live in `tests/test_scratch_budget_artifact_children.sh`: stale sibling
  discovered beside a fresh one, `.git` tree not descended, symlink not followed,
  ordinary directory ignored, depth bound respected.

### Expired Scratch content: directory and file rules

`diskm scratch-sweep --expired --clean` (job `scratch-expired`; interval and
deadline are `EXPIRED_SWEEP_INTERVAL` and `EXPIRED_SWEEP_DEADLINE` in
`rust/src/time_windows.rs`) applies the whole-directory rule to direct children
of registered Scratch, each run
under `runs/<date>/<repo>/<run>` (operator decision 2026-11-22), and direct
children of the shared umbrella containers `tmp/` and `worldarchitect.ai/`
(operator decision 2026-11-26; the umbrella directories themselves stay):

- **Folder rule.** A candidate whose newest content (the newest regular-file
  mtime strictly under it, excluding `.git` contents; a candidate with no
  regular file falls back to the max of mtime and ctime over every entry plus
  the root's own mtime) is past the content floor is removed **whole**, even
  when it holds old files beside newer ones. After the directory pass, the
  scheduled sweep runs the individual-output pass only on recognized
  files in registered independent media directories. Those files are judged by their own content
  age and ordered largest first, even if siblings are recent or protected.
  Parent holds cover their subtrees. A sibling-only hold does not hide another
  eligible file. For diagnostics, preview with
  `diskm scratch-sweep --outputs --path ABSOLUTE_FILE`.
  `--large-files` limits this pass to files at least 10 MiB allocated. Ctime and directory times are
  change detection, not age: a candidate with any timestamp at or after the
  start of its walk is not eligible, staging re-walks it and defers it unless
  every entry's path, inode, mtime, ctime and size match the plan (so a
  hardlink rewritten mid-walk or a restored mtime defers it), and the staged
  and recovery checks still compare them with the persisted intent. Content is judged only from a complete walk; any
  unreadable path, device crossing or deadline defers the candidate and all its
  ancestors.
- **Completed builds.** For registered build runs, the hourly sweep uses
  `COMPLETED_BUILD_HOURS` after both verified completion (or `abandoned` finish
  with an exited owner outside `--release-build`, operator decision 2026-12-26)
  and the last content change. Only a live (completed-only, macOS) or exited owner qualifies. The cleaner rechecks the
  receipt at staging, checks open files and working directories, and honors
  evidence holds. Linux requires an exited owner. An explicit stricter `--min-hours` wins. Allocate backups
  as evidence. Runs with Git metadata, protected files, or `backup` or `archive` in their bundle ID retain
  ordinary protection, as do evidence runs and live abandoned runs.
- **Protected descendants.** A protected descendant blocks removal of every
  ancestor up to the Scratch root and is an opaque, indivisible subtree: any
  path equal to, inside or containing an `evidence-holds.json` entry (active
  open PRs updated within `CONTENT_FLOOR_HOURS`, plus manual holds), and runs
  whose lease owner is live (except completed builds above), unknown, or unreadable. Scratch `evidence/` trees
  and `--kind evidence` runs expire on the same `CONTENT_FLOOR_HOURS` floor
  unless actively held in `evidence-holds.json`. Unreadable paths defer only
  their own candidate (`deferred:incomplete`) and never blind unrelated
  candidates. A fresh or protected file keeps its enclosing directory in
  place. The output pass evaluates other files individually and rechecks
  each file and its ancestors for active work before staging.
- Removal is staged (`<root>/.diskm-expired/`), rechecked on the staged tree
  (open files, holds, active lease, newest content) and restored on any doubt;
  interrupted stages are recovered at the next run. Before deleting a verified
  staged unit, any repository inside it with unpushed commits on `HEAD` must
  push first (existing non-`main`/`master` branch, else
  `refs/heads/diskm-archive/<unit>-<short-sha>`); a missing remote or push
  failure blocks deletion and restores the unit as
  `deferred:restored:push-failed` (or `deferred:restore-blocked` if restore
  fails). Uncommitted working-tree edits in an otherwise unheld candidate are
  disposable; committed Git state is disposable only after a verified remote
  push succeeds (operator decision 2026-12-24; see `AGENTS.md`).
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

## Operational gotchas (learned the hard way — details in roadmap/ and beads)

### Removal verdict = no veto AND at least one proof (operator decision 2026-11-12)

"maybe safe set should be OR vs AND" — `artifact_removal_verdict` keeps an entry only
for a veto: protected/never-delete, `.diskm-ballast` and dot/OS top-level names, symlink,
live or unknown lease owner, AO ownership, live cwd, open file, volume identity,
secret-like or ignored user data, an unverified/dependent remote, unreachable Git
objects, content written within the last hour (`kept:recent-activity`), or
unmeasurable mtime. Otherwise one
proof suffices: age (class floor, worktrees at the default content floor, `DISK_MAGICIAN_AGE_FLOOR_MINUTES` >= 120),
on-origin, rescued (`scripts/lib/rescue_ref.sh` pushes `refs/diskm-rescue/...` first),
rebuildable, producer-released, operator-named (`DISK_MAGICIAN_OPERATOR_TARGETS`).
Dirty or unpushed repositories require a successful complete rescue to an
independent remote; age or producer release alone never preserves those changes.
Secrets and ignored user data cannot be rescued by this helper. With no proof,
the result is `kept:no-proof`. Read-only qualification never pushes a rescue ref.
The original emergency design proposed stepping the age floor from 24 to 2 hours.
The current default is the single default-content-floor pass described above. Original design:
`~/roadmap/reclaim-safe-set-or-design-2026-11-12.md`. The bullets below predate this change.

### Why scratch reclaim "reports success" and frees nothing (2026-10-29 → 11-03)

Each of these was measured, and each looked like "the fix" until measurement
contradicted it. Check them in this order before proposing a reclaim change:

- **The binding cap is `kept:unproven-content`, not the trigger.**
  `scripts/lib/artifact_verdict.sh` returns it when `c14_ephemeral_retention()`
  cannot prove a retention rule for the entry's class. Arbitrary agent scratch
  names (`relocated-tmp`, `test-loc-review`, `advice-primary-pair-*`) are not in
  that class map, so ~118 GiB of unleased, no-live-owner orphan stays put under
  *any* trigger/floor/shape/rate setting. Widening the class map is the change
  that matters; tuning the trigger is not. Row **E8** now exists for the Scratch
  volume: a direct child of the registered `scratch`-class root (real directory,
  non-dot, never a symlink, one path component) is declared ephemeral at 1440 min,
  the same retention as the other volume rows. Deeper paths and top-level files
  stay `kept:unproven-content`, and lease / live-cwd / open-file / secret /
  repository / recency gates all still run first.
- **`scratch_budget_content_mtime --strict` returns 1 for any tree containing a
  symlink.** Moved-`/tmp` and checkout scratch are full of them, so the largest
  orphans were never candidates at all (a 32 GiB directory silently excluded).
  Callers should fall back to the best-effort walk, which reads file mtimes and
  never traverses a link (`find` without `-L`). With that fallback in a branch
  (PR #293, since superseded by a redesign of `volume_reclaim.sh`), the candidate
  set measured 7.2 → 166 GiB — re-measure against current main rather than
  assuming that landed.
- **Trim exists — do not grep for the `fstrim` binary.** `scripts/volume.py`
  issues a raw `FITRIM` ioctl (`fcntl.ioctl(fd, 0xc0185879, …)`). Grepping for
  "fstrim" finds nothing and yields the false conclusion "there is no trim step".
  Measured proof it works: `status=trimmed host_free_delta=6.90 GiB` and
  `+8.90 GiB` on consecutive hourly runs, with `image_reclaimed` matching to
  225 KB. A manual `sudo fstrim` right afterwards legitimately prints ~4 KiB
  because there is nothing left to trim.
- **`--clean` can delete exactly one entry.** The walk breaks once usage is at or
  below the stop rate. The rate is `DISK_MAGICIAN_SCRATCH_TARGET_PCT`, else config
  `volumes.classes.scratch.target_pct` (default 50); the trigger is the sibling
  `trigger_pct` (default 70). Reaching top-level allocations is a *shape* problem,
  not a knob problem: main still enumerates `find -mindepth 3 -maxdepth 3`, so
  `relocated-tmp`, `test-loc-review` and `advice-*` are unreachable at any env value.
- **A scheduled unit pinned to `candidates/<sha>/venv/...` ignores every deploy.**
  `diskm-scratch-reclaim.service` was pinned that way while its siblings ran
  `/home/jleechan/.local/bin/diskm`; deploys were invisible to it for days. If a
  merged fix "does nothing", compare `systemctl --user cat <unit>` against
  `~/.disk_magician_state/deployed.json` before re-debugging the code.
- **`deploy_uv_tool.sh` cannot run while `sync_package_tree.sh --check` fails.**
  It requires a clean tree, `HEAD == origin/main`, *and* zero package-tree drift.
  When root scripts are changed and merged without syncing `src/disk_magician`,
  main itself is undeployable: fix is `scripts/sync_package_tree.sh` committed in
  its own PR, then deploy.
- **The Evidence Gate validator only reads text on the same line as the label.**
  `**Commands and results:**` followed by a fenced block on the next lines counts
  as an empty field (`placeholder or empty evidence field`). Put a sentence after
  the label, then the block. Validate locally before pushing:
  `python3 .github/scripts/validate_evidence.py < body.md`.
- **Never `rm -rf /tmp/*` on this box.** `/tmp` carries fuse mounts of other
  hosts (`mac-evidence-baseline-mount`, bridge mounts, RustDesk cliprdr). Use
  `-xdev` and exclude mountpoints explicitly, or a "clean temp" deletes data on
  the other machine.
- Snapshot mode holds an mkdir lock (`~/.disk_magician_state/snapshot.lock`);
  concurrent runs skip, they don't queue.
- `cleanup_tmp.sh` defaults to DRY-RUN; callers must pass `--clean`.
- Colima's sparse disk only shrinks via in-VM `fstrim`; when the HOST disk
  hits ~100% the guest wedges with I/O errors and can't trim — recover with
  `colima stop && colima start` then `colima ssh -- sudo fstrim -av`.
  Prevention: the retired Python pressure-sweep job (free < 40G gate).
- Snapshot JSON is schema_version 2: coverage_pct is dedup-corrected
  (raw value preserved at `snapshot_metadata.coverage_pct_raw_v1`);
  `residual_gb`/`residual_delta_gb` track unmeasured space;
  `topdown_coverage` embeds the nightly frontier scan when
  `~/.disk_magician_state/frontier_last.json` is younger than `SNAPSHOT_STALE_AFTER` (`rust/src/time_windows.rs`).
- Backup/history repo: `~/.disk_magician_backup` (host profile
  `backup/jeffreys-macbook-pro/`); full history is anchored by branch
  `archive/pre-reset-20260711` — do not `git gc --prune` there casually.
- `~/.hermes_prod` and `~/.openclaw.bak` are symlinks to `~/.hermes` —
  naive `du` over home-dir args triple-counts them.
- **Deletion log is the reclaim list.** Every deletion path must log to
  `~/Library/Logs/disk-magician-deletions.log` via `deletion_log`; before any
  disk investigation or cleanup, read this machine's reclaim ledger
  (`diskm reclaim-ledger --read-existing`; check the generation date; reading guide `docs/known-reclaim-dirs.md`) and the last
  7 days of that log: those directories are the known growers; re-clean them
  first. Log from a removal primitive (`quarantine_remove`, `wrh_remove_now`,
  `strip_dir`, `rm_logged`), not per script; a caller that already logs the
  same path sets `DM_DELETION_LOGGED=1` on that one call.
  `tests/test_deletion_log_coverage.sh` and T18 in `tests/test_removal_sites.sh`
  fail when a deleter has no logging route.

## Design doc

`roadmap/2026-07-11-total-coverage-snapshot-v2.md` — frontier-BFS coverage
architecture, critic findings, implementation order. Beads track remaining
work (`br search disk`).

## Machine-local safety guidelines (safety.local.json)

Machine-specific safety rules live in a gitignored `safety.local.json`
(repo root or `~/.config/disk-magician/` — schema in
`safety.local.json.template`): never_delete globs, protected_live_paths
(dirs owned by running processes), needs_decision (paths awaiting a human
push-or-discard call), and min_stale_days. The cleanup scripts consult it
via `scripts/safety_lib.sh` and fail closed on unreadable rules. Before ANY
manual deletion, run `scripts/safety_check.sh <path>...`.

## Machine-local findings (findings_wiki/ — fork-tracked knowledge)

`findings_wiki/` holds one doc per durable machine finding (hotspots, traps,
root causes) — git-tracked in each machine's FORK, never upstream (upstream
carries only README + TEMPLATE; `scripts/findings_lint.sh --upstream` asserts
purity). At the START of any cleanup or measurement session, read the active
findings (`scripts/safety_check.sh --findings`). When you discover a new
hotspot/trap, add BOTH a findings_wiki doc (knowledge, fork commit) and a
safety.local.json rule when enforcement applies — cross-linked. Keep findings
commits separate from code commits so code can be cherry-picked upstream.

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
