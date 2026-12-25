# Disk Magician operator playbook

Start with the [repository instructions](../AGENTS.md). Use this playbook for the operating procedure and historical context. See [Find a Scratch creator](#find-a-scratch-creator) for attribution.

**Measurement invariant (hard):** For a complete size, age, or reclaimability claim, recurse every real directory at or above 100 MiB until the measured directories are strictly under 100 MiB or each remaining leaf is a file. Exactly 100 MiB descends. If descent cannot finish, report incomplete coverage. Details: the measurement rule below.

## One operational entry point — `diskm` (hard)

Drive all disk operations through the Disk Magician CLI: diagnosis, history,
status, cleanup, safety checks, and scheduled maintenance. Reuse an existing
subcommand first. If a capability is missing, extend the same CLI and test its
dispatch, safety gates, and outcomes; never invent an ad-hoc runner, parallel
workflow, or separately operated script. Existing scripts are implementation
helpers behind the CLI, not additional interfaces agents must discover.

Use `diskm`. Both `diskm` and `disk-magician` are packaged entry points for
`disk_magician.cli:main`. Keep scheduled jobs on that shared dispatcher.
New operational commands and scheduler integrations must use this shared
dispatch. Migrate legacy direct-script schedules with behavior and safety
checks; their current existence is not permission to add more. Build, package,
and isolated test harnesses may call internal files directly.

## Fast-Path Execution Protocol — `<10s` Zero-`du` Triage -> Parallel `flash` Cleanup (hard)

When the user invokes `/diskm`, asks why disk space is low, or requests a disk cleanup, **start working within 10 seconds** without launching a 15-minute `diskm audit` whole-disk `du` walk first:

1. **Step 1 (`<10s` Zero-`du` Triage — run in parallel in a single turn)**:
   - `df -h /System/Volumes/Data /Volumes/diskm-scratch /System/Volumes/VM` (macOS) or `df -h / ~/Scratch` (Linux)
   - `diskm check-launchd-fleet` (macOS fleet liveness)
   - `diskm reclaim-ledger --read-existing` (instant pre-computed per-host reclaim ledger; never `--stdout` first)
   - `diskm history growth-top10 --days 7` (instant 7-day floor + top-10 growing buckets from git-backed snapshot history)
2. **Step 2 (Parallel Cleanup Qualification)**:
   - Preview non-contending lanes in parallel when host resources allow. Use the
     matching dry run with the same roots, filters, and age settings as the
     intended cleanup. Apply only verified paths within the operator’s scope,
     with the command’s required approvals. If a cleaner cannot apply that
     exact scope, keep its results in the preview.
   - Start with Scratch (`diskm scratch-prune --dry-run`) and the relevant
     worktree previews (`diskm slim-worktrees`, `diskm cleanup-worktree-deps`,
     `diskm cleanup-worktrees`, then `diskm cleanup-worktree-venvs`). Preview
     other approved scopes using the matching commands in the tier list below.
3. **Step 3 (Zero-Reclaim / Silent-Preservation Diagnostic Rule)**:
   - Never report *"canonical stack is exhausted"* when free space is still below target. If a cleaner exits `0` with `0 B` reclaimed, inspect the skip breakdown (`kept:lease-busy`, `ao-owned-or-unknown`, `kept:admin-unknown`, `kept:recent-activity`, `dirty-or-untracked`) and verify `~/.disk_magician_state/worktree_leases/.owner-mutation.reuse-lock` is not wedged before concluding nothing is reclaimable.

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

## Individual generated outputs in mixed-age builds

Run `diskm scratch-sweep --outputs` for a fresh preview of recognized generated
media, compiled objects, caches and logs in managed Scratch build runs. Each
file uses its own content age from `CONTENT_FLOOR_HOURS`, so a recent sibling
does not renew it. Candidates are ordered by allocated size, largest first.
Add `--clean` to apply, or use `--path ABSOLUTE_FILE` to check one file.
`--large-files` restricts the same behavior to files at least 10 MiB allocated.
Explicit paths identify files. Unscoped `--expired --clean` first performs the
directory expiry pass, then runs a bounded individual-output pass over managed
build runs even when sibling content is recent or held. An explicit
`--expired --path DIRECTORY` retains its directory-only scope. System temp
continues to use its existing exact-root policy.

The individual pass uses the existing lease, evidence, repository, identity,
hard-link, open-file and working-directory checks. A parent hold protects all
files beneath it. A hold on one sibling leaves unrelated candidates
independently eligible. Evidence, source code, databases, archives, live
producers and unknown formats remain protected. Clean runs use a separate
discovery checkpoint and recover interrupted file transactions. A preview
starts fresh after timeout, so narrow it with explicit paths.

The scheduled Scratch job reserves one third of its deadline, capped at
`SCAN_DEADLINE`, for the independent file pass. Read the nested `outputs`
result separately. Preview counts can overlap when a whole unit is eligible.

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

## Standing agent session-store retention

Under the 2026-12-03 standing operator rule (floor lowered on 2026-12-24), `diskm session-prune` manages aged transcript files inside the six explicit agent session roots under `$HOME`: `.codex/sessions`, `.codex/sessions_archive`, `.claude/projects`, `.gemini/antigravity-cli/brain`, `.hermes/sessions`, and `.pi/agent/sessions`.

- Use `diskm session-prune` for a read-only preview. Scheduled Mac (`launchd`) and Linux (`systemd`) jobs call `diskm session-prune --clean` on the `SESSION_PRUNE_INTERVAL` cadence.
- For ordinary session files, only regular files strictly older than `SESSION_STORE_FLOOR_DAYS` (defined in `rust/src/time_windows.rs`) are eligible. `--min-days` may only raise the retention floor above `SESSION_STORE_FLOOR_DAYS`; lower values are rejected with exit code `2`.
- `evidence-holds.json` keeps any file it covers.
- The default run applies `GEMINI_ARTIFACT_FLOOR_DAYS` to individual generated files strictly older than that floor under `~/.gemini/antigravity-cli/brain/<UUID>/.system_generated/`. The exact formats are `steps/<n>/output.txt`, `tasks/task-<n>.log`, and `logs/media/step_<n>_media_<n>.jpg` or `.png`, with decimal indices. An explicit `--min-days` disables the shorter window. Transcripts, JSONL chunks, scratch files, arbitrary images and other stores retain the session floor.
- Conversation files within `SESSION_STORE_FLOOR_DAYS`, Claude auto-memory (`*/memory/*` and `MEMORY.md`), SQLite/database files (`*.sqlite*`, `*.db*`), `~/.codex/state*.sqlite`, `~/.codex/log`, `~/.gemini/antigravity-cli/conversations`, config files (`settings.json`, `settings.local.json`, `.gitignore`), symlinks, and cross-device or non-user-owned entries are always preserved.
- Removals are logged to the canonical deletion log and recorded as a terminal receipt under `receipts/session-prune/`.

## Investigation methodology — fleet, existing ledger, floor/buckets, bounded audit

Disk-fill investigations in this repo MUST follow a fixed pre-analysis
sequence (added 2026-07-30 after four "200 GiB does not exist" misses that
underestimated cumulative-reservoir growth):

-1. **Verify the scheduled jobs are alive BEFORE trusting any floor/history
    number.** A floor computed from a dead collector is not a floor; report an
    unhealthy fleet as the primary finding. Installed is not running.
    - The native jobs are snapshot, scratch-pressure (Linux: scratch-reclaim),
      scratch-expired (Linux: `diskm-scratch-expired.{service,timer}`),
      tmp-scratch (Linux: temp-clean), state-commit, evidence-holds,
      home-godot-cache (macOS), and session-prune (Linux:
      `diskm-session-prune.{service,timer}`). Other
      templates in `launchd/` belong to retired jobs and call commands native
      `diskm` does not have; do not install them.
    - macOS: each `launchd/com.jleechanorg.disk-magician-<job>.plist.template`
      job must show a `run interval` in
      `launchctl print gui/$(id -u)/com.jleechanorg.disk-magician-<job>`.
    - Linux: `systemctl --user list-timers` must list the timers rendered from
      `systemd/*.timer.in`, and `diskm volume path scratch` must succeed
      (`diskm-scratch.service` mounts the Scratch image via its fstab entry).
      State-commit is installed only where the host has its own backup remote.
    - Install or repair: render each template with
      `python3 scripts/render_template.py <template> <destination>` (it fills
      windows from `diskm time-windows`; pass other placeholders with `--set`),
      then `launchctl bootout`/`bootstrap` the job, or `systemctl --user
      daemon-reload` and `enable --now` the timer.
    - Inspect a live plist only with `plutil -p <plist>` or
      `plutil -extract <key> raw -o - <plist>`; the bare `-extract` form
      overwrites the plist
      (`findings_wiki/2026-09-11-plutil-extract-in-place-rewrite-corrupts-plists.md`).

0. **Consult prior memory files before live probes & recognize full disk readability.**
   Empirical verification on 2026-08-30/31 confirmed that **ALL user-data and TCC
   paths (`MobileSync`, `Mail`, `Messages`, `Containers`, `Group Containers`, `Safari`,
   `HomeKit`, `PersonalizationPortrait`, `Suggestions`) ARE 100% READABLE AND ACCESSIBLE**
   to the scanner with zero permission walls (total user TCC data is ~4.6 GiB).
   **Stop assuming parts of the disk are unreadable or that a 200+ GiB "TCC permission wall"
   exists.** The system residual floor consists of active browser code_sign_clones
   (`/private/var/folders/.../X/`), APFS local snapshots (`com.apple.os.update-...`),
   and system daemon state (`/private/var/db`). Measure directly with bounded timeouts.

0b. **Read the existing per-host reclaim ledger** (`diskm reclaim-ledger --read-existing`)
    before any deeper live probe. The existing state resolver selects the Mac
    configured `~/.disk_magician_backup` or Linux XDG state root; do not hardcode
    a different host's path. This reads `<state-repo>/reclaim/known-reclaim-dirs.md`
    without regenerating history or writing state. `--stdout` regenerates a preview
    and is NOT the cheap read-first path. Missing/unreadable/stale reports are
    explicit evidence gaps, never evidence of no growth; diagnosis may continue.
    `audit` prints fleet health and this report synchronously before its scanners.
    Check current CPU/RAM/I/O and the existing resource gate before starting the
    bounded deeper audit; defer heavy scans when the host is saturated. The report
    it lists this machine's cleaned roots, fast regrowers, growth vs floor and
    uncovered rows, with a stale-ledger banner. Machine-specific paths and sizes
    belong there, never in repo docs. It is a report over `monitored_dirs`
    (`config/config.json`, the one list of directories to check), not a second
    list: add roots it flags as not-monitored to `monitored_dirs`.

1. **Find the seven-day floor** before proposing anything. Use the lowest
   observed `df used` within the last seven days and report the 30-day window
   separately. Start with `diskm history diff --days 7` and
   `diskm history diff --days 30`. For direct Git inspection, get the host’s
   state repo from `diskm state status`, then use
   `git -C <state-repo> log -- ledger/topdown-5g.json` and
   `git -C <state-repo> show <sha>:ledger/topdown-5g.json`.
   Report each floor date, value, and gap from current used space.
   **Coverage gate (hard):** never treat `disk_snapshot.json`'s
   `disk_used_gb` as a floor when `snapshot_coverage_pct` (or
   `snapshot_metadata.coverage_pct`) is **< 70%** — low-coverage mins
   are bogus (e.g. 714 GiB at 5.5% coverage). Prefer the ledger floor when
   `ledger/topdown-5g.json` has a commit within `LEDGER_STALE_HOURS` (`rust/src/time_windows.rs`); if the ledger is
   older, say so and do not invent bucket deltas from stale ledger HEAD.
   Live snapshot path:
   `<state-repo>/snapshots/disk_snapshot.json` (legacy
   `backup/<host>/` is frozen — bead `disk_magician-q9x`).

2. **Pull per-directory granularity buckets** from that same ledger (the
   schema stores every ≥5 GiB entry it observed with `size_mb`). Do NOT
   run a fresh `du` sweep on the loaded disk — `du` repeatedly stalls
   >60s on this box under load, and a stalled du is a timed-out du.
   Compare the buckets at the floor snapshot vs the current snapshot
   and present the **per-path before/after delta table**. Every "x GiB"
   cited in the report must be from the ledger, not from a proxy.

3. **Then** supplement with cheap spot-checks only for items the ledger
   doesn't cover (small dirs, new dirs created after the last snapshot).
   Always re-measure per item before deletion (smoke-test memory:
   0.00002 GiB "verified" was actually 2.4 GiB+).

4. **System Residual & Mega-Table Invariant**: All disk breakdown reports
   must recursively itemise every real directory at or above 100 MiB until
   measured leaves are files or directories strictly under 100 MiB. Any
   unexplored directory at or above 100 MiB remains on the unfinished frontier
   and makes coverage incomplete. When residual unaccounted space is >10 GiB, run
   `./scripts/check_system_residual.sh` to check system staging paths
   (`/private/var/dirs_cleaner`) and `deleted_helper` unified logs for
   `removefile error ENAMETOOLONG`. Clean via `./disk_magician.sh cleanup-dirs-cleaner --clean`.

The canonical read of this rule lives at
`~/.claude/CLAUDE.md` → "Disk diagnosis — three concurrent lanes"
(composition: whole-disk top-down + snapshot deltas + safety-gated quick
wins). The floor-and-buckets requirement above is the **specific
pre-analysis order** for this repo's investigations, on top of that.

## Proactive floor deltas — unprompted on every disk turn (hard)

Whenever the disk is the subject (status, "how's the disk", cleanup, a
free-space alert, an investigation), do this **without being asked**, then act:

1. Compute the **7d and 30d floors** (lowest used) and report `current − floor`
   for each, plus per-path deltas where buckets exist.
2. Act on the actionable deltas through `diskm` scripts within the safety
   guidelines, and report what was reclaimed (measured by `df`, not `du`).
   Ask only before a delete that falls outside the guidelines.
3. **Never stop at "no valid floor".** If `diskm history diff --days N` reports no
   valid ledger, fall back, label the source, and keep going:
   - used-space floor: daily minimum of `host_disk.used_kb` in
     `~/.disk_magician_state/disk_observer.jsonl{,.1,.2}` (df-only; report the
     earliest date it covers if that is shorter than N days);
   - bucket deltas: committed snapshots in
     `git -C ~/.disk_magician_backup log -- snapshots/disk_snapshot.json`, only
     where `snapshot_coverage_pct >= 70`.
   A missing or invalid ledger is itself a finding: say so first and name the
   fix (the root frontier run must reach `mode=complete`).
4. A daily minimum can be a transient dip (a purge in flight); report the
   minimum and the typical daily minimum, not the minimum alone.
5. Check the producer rate before grinding reclaim: if free space falls faster
   than you reclaim (Colima datadisk allocation is the usual one), stop the
   producer first (ask before pausing CI runners) rather than loop.

## 6-tier routine cleanup stack — unified safe maintenance

> The jobs in this section belong to the retired Python runtime and are not installed. Their windows are historical; current defaults come only from `rust/src/time_windows.rs`, and the active native templates are rendered with `scripts/render_template.py`.

**Emergency reclaim order:** Use the repo’s [diskm skill](../.agents/skills/diskm/SKILL.md) and the user-scope `disk-reclaim-playbook` skill. The first steps find the producer, apply per-worktree sparse exclusion where appropriate, and reclaim then trim Linux Scratch. Those steps accounted for ~108 of ~250 GiB recovered on 2026-11-13. For a parallel fleet cleanup, use [diskm-emergency](../.claude/skills/diskm-emergency/SKILL.md). It checks active cmux paths and removes eligible temp and Scratch directories oldest first until each volume has 25% free or candidates run out. The six tiers below cover routine maintenance.

When cleaning or recommending disk cleanups on this workstation, execute the canonical 6-tier stack via `./disk_magician.sh clean` (or `--routine`), or fan out the tiers in parallel across `flash` subagents for large reclaims. Do not guess, write ad-hoc scripts, or require user steering to identify the primary high-yield cleanup targets:

1. **Tier 1: Scratch Volume, Developer Caches & Temp (Safe, 10–150+ GiB)**:
   - Scripts: `cleanup_scratch_top_level.sh` (`scratch-prune`), `cleanup_tmp.sh`, `cleanup_pr_scratch.sh`, `cleanup_llm_inspector.sh`, `cleanup_dev_caches.sh`
- Targets: C14-recognized top-level and managed Scratch entries older than the default content floor (preserving `.diskm-ballast`, live PIDs, active leases, secrets, and dirty/unpushed repositories), `/private/tmp` ephemera, and compiler/npm/cargo/test caches (`cleanup_dev_caches.sh` runs last so its `~/Library/Caches` walk does not hold `.owner-mutation.reuse-lock` ahead of fast cleaners).
- `diskm clean` uses the measured host-free `<40 GiB` and Scratch-used `>=70%` thresholds only as triggers. Budget eviction is enabled only when the process also carries an operator-configured `DISK_MAGICIAN_SCRATCH_LRU_BUDGET_PCT=1..99`; pressure measurements never choose the percentage or create approval. A healthy host skips budget eviction even if the setting exists. If the trigger fires without a valid setting, `diskm clean` uses conservative `--available-floor` cleanup.
- The automatic budget branch and `--budget-preserve-content-keeps` use the default content floor; only C14 `remove` verdicts are eligible there, so dirty, not-pushed, secret-like, ignored-data, unproven-content and unknown checks remain protected. Direct manual `scratch-prune --budget-pct` callers keep their explicit selected `--budget-floor-minutes` control, passed into C14 with the existing 60-minute minimum.
- `diskm clean --dry-run` preserves the dry-run argument. Its budget projection uses candidate-size estimates and reports physical budget attainment as `unknown` when shared allocation cannot be ruled out. A completed clean measures Scratch usage after the pass; safe-candidate exhaustion above target reports `budget_unmet=1` with exit 75, while incomplete measurement reports `budget_unmet=unknown`. Data-volume free-space before/after is an observed interval delta, not bytes attributable to this cleanup alone.
- Correct target arithmetic example: on a 200 GiB Scratch quota at 80% used (160 GiB allocated), a 20 GiB recovery target is 70% used; a 40 GiB recovery target is 60% used. Budget targets are percentages of quota usage.
2. **Tier 2: Xcode & Simulator Caches (Safe, 10–50+ GiB)**:
   - Script: `cleanup_xcode.sh`
   - Targets: rebuildable `~/Library/Developer/Xcode/DerivedData` and CoreSimulator temp/caches.
3. **Tier 3: Container VM & Docker Disk Reclaim (Safe, 20–80+ GiB)**:
   - Script: `cleanup_colima.sh`
   - Targets: Colima VM Docker prune (unused images/containers) + in-VM `fstrim -av` to shrink the host sparse disk (`~/.colima/_lima`).
4. **Tier 4: Browser Sessions, Code-Sign Clones & Cloud Caches (Safe / Gated, 10–60+ GiB)**:
   - Scripts: `prune_aside_sessions.sh`, `cleanup_code_sign_clones.sh` (requires `CODE_SIGN_CLONES_APPROVED=1`), `evict_fileprovider.sh` (requires `FILEPROVIDER_EVICT_APPROVED=1`)
   - Targets: Aside sessions past the default content floor of measured content inactivity (session-name dates do not establish age), dead macOS `code_sign_clone` bundles past the default content floor, and uploaded/closed local CloudStorage FileProvider files past the default content floor. Explicit per-run age overrides remain available; C14, open-file, provider-state, and approval gates still apply.
5. **Tier 5: Agent State Compaction, SQLite Vacuum & Rotated Logs (Safe, 5–20 GiB)**:
   - Scripts: `cleanup_antigravity_brain.sh`, `cleanup_codex_db.sh`, `vacuum_hermes_state.sh`, `cleanup_codex_documents.sh`, `cleanup_supervisor_logs.sh`, `cleanup_uv_cache.sh`
   - Targets: retains Antigravity brain artifacts for 21 days and migration backups for 30 days, while preserving `conversations/` history; nested Antigravity worktrees and dormant Codex task documents use the default content floor. SQLite vacuum and orphaned uv-tool wheel cleanup retain their content-aware behavior. Rotated supervisor logs use the default content floor; active logs and state remain protected.
6. **Tier 6: Worktree Slimming, Dependency Stripping, Dormant Worktrees & Venvs (Safety-Gated, 30–180+ GiB)**:
   - Scripts (run in order): `slim_worktree_checkouts.sh` (`slim-worktrees`), `cleanup_worktree_deps.sh` (`cleanup-worktree-deps`), `cleanup_worktrees.sh` (`cleanup-worktrees`), `cleanup_worktree_venvs.sh` (`cleanup-worktree-venvs`), `cleanup_claude_state.sh`
   - Targets: evaluates worktree inactivity at the default content floor for sparse checkout, rebuildable `node_modules`/`target`/`.mypy_cache`, merged/pushed worktree removal, and `.venv`/`venv` stripping.
   - **GATING**: `WORKTREE_APPROVED=1` remains required where the command requires it. Recency never overrides live-cwd, C14 lease, hidden-state, source-preservation or AO ownership (`C` container vs `P` project `worktreeDir`) gates; AO-owned worktrees use the default content floor while retaining their separate ownership veto.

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

## Never-delete list (hard)

`~/.codex/state*.sqlite`, `~/.codex/log`, `~/.gemini/antigravity-cli/conversations`,
Claude auto-memory (`*/memory/*` and `MEMORY.md`), `*.sqlite*`/`*.db*`, and any
conversation file within `SESSION_STORE_FLOOR_DAYS`. Only the enumerated Gemini generated artifacts above use the shorter window. Regular session files strictly
older than `SESSION_STORE_FLOOR_DAYS` inside the six explicit roots are handled only
by the standing `diskm session-prune --clean` rule (operator decision 2026-12-03).
`evidence-holds.json` keeps any file it covers.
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

## Disposable content uses the default content floor

**The default is `CONTENT_FLOOR_HOURS` in `rust/src/time_windows.rs`, the single definition of every default time window** (operator decision 2026-11-22; it replaced the 2026-11-13 value). It applies to disposable cleanup. This applies to Scratch, temporary trees, generated build/cache artifacts, nested worktrees, dependency folders, venvs, and AO worktrees. Worktree recency uses `worktree_is_recently_active_minutes`; `.git` metadata is not content activity. `safety_worktree_floor_minutes` and `safety_disposable_recency_floor_minutes` provide the shared baseline; machine config or caller-selected larger floors may raise it.

`diskm emergency` makes one pass at the default content floor. Lower ages require an explicit operator option or environment on that invocation; no automatic 24/12/6/2-hour descent. The native worktree archive job inherits the shared content floor on both hosts. A longer configured floor still applies. Explicit emergency overrides remain scoped to the calling cleanup.

Age is only one condition. Live cwd, open files, active/unknown leases, AO ownership, secret material, unmeasurable activity, and failed preservation checks still keep the affected content. Source files remain in the worktree when only an untracked rebuildable venv is stripped. Full worktree removal or stripping unrelated data still applies its current content/source-preservation checks.

Do not shorten retention for durable backups, session stores, history, credentials, or other explicitly retained data to meet this disposable-content floor.

### Historical worktree recency policy (superseded)

The following records preserve earlier age-floor decisions. Their 3-day/7-day values and age shortcuts do not set current defaults; use the default content floor above. Separate ownership and preservation vetoes remain active.

<details>
<summary>Previous worktree age floor amendments (historical)</summary>

**Amended 2026-10-08 (user decision; floor superseded 2026-11-12 by 48 h above):** `scripts/cleanup_worktrees.sh` used a
3-day floor for ALL worktrees (`safety_worktree_floor_days`; the
`worktree_min_stale_days` config key may only raise it). Every other condition
below is unchanged (clean, no unpushed commits, not live-cwd, not locked, not
AO-owned, merged or gh-verified). The venv strip, Claude-state and hygiene
scripts keep the 7-day floor. Read "7 days" below as 7 for those scripts and 3
for `cleanup_worktrees.sh` and `cleanup_worktree_deps.sh` (dependency dirs only:
`node_modules`, `target`, `.mypy_cache`). Those two read `worktree_min_stale_days`
(default 3), not `min_stale_days`, so a machine-local `min_stale_days: 7` does not
raise their floor; set `worktree_min_stale_days` to do that. For
`cleanup_worktrees.sh`, every removal candidate at any age runs the hidden-state
(secret files, assume-unchanged) and AO/live-cwd gates. `cleanup_worktree_deps.sh`
only strips rebuildable dependency dirs and does not run the hidden-state check;
it relies on fail-closed recency, live-cwd, AO and `safety_gate` checks.
`cleanup_worktrees.sh` also treats a clean worktree as removable when its branch tip is
already on `origin` (live `git ls-remote` equals HEAD; any failure keeps it preserved), since
the branch ref and the remote copy both survive. A clean DETACHED worktree is removable
the same way when its HEAD is an ancestor of a tip origin advertises live (`ls-remote`
heads and PR heads, never stale remote-tracking refs; failure or timeout keeps it);
the ledger and deletion-log lines carry `reason=detached-on-origin`.

**A git worktree touched within the last 7 days is PROTECTED.** No script,
sweeper, launchd job, or agent in this repo may delete, archive, strip
(including its `venv/`), or `git worktree remove` it — regardless of merged
PR, clean status, zero-ahead, or disk pressure. 7 days is a floor, not a
target; `safety_min_stale_days` may raise it, never lower it.

**Sole exception (bead `disk_magician-plf`, user-directed):** in
`scripts/cleanup_worktrees.sh` only, and only while its own floor is the
default 7 days, a worktree that canonical `worktree_is_recently_active` reports
as not active within 3 days may be ELIGIBLE when ALL hold: `git status
--porcelain --untracked-files=normal --ignore-submodules=none` is empty (no
tracked changes, no untracked files; `normal` reports an untracked directory as
one `??` entry, which gives the same empty/non-empty answer as `all`);
no index entry is assume-unchanged or skip-worktree; no ignored secret-like
file exists (case-insensitive `.env*`, `*.pem`, `*.key`, `*.p12`, `*.pfx`,
`id_rsa*`/`id_ed25519*`/`id_ecdsa*`/`id_dsa*`, `.npmrc`, `.netrc`, `*credentials*`, `secrets*`); HEAD is an ancestor of
main or matches a gh-verified MERGED PR head (bead `ueh`); no live process has
a cwd inside it; it is not locked; and it is not under an AO worktreeDir
(`*ao/data/worktrees/*` or the AO config, which, if present, must be readable). Any
unknown keeps it protected. `DISK_MAGICIAN_MERGED_WORKTREE_MIN_DAYS` may
raise the 3, clamped to [3,7]; nothing else may lower the 7-day floor, apart from the override below.

**Sole override to the floor (user decision 2026-10-20, "remove the overly strict
gate"):** `scripts/worktree_remove_hook.sh` (and nothing else) accepts the env-only
opt-in `DISK_MAGICIAN_REMOVE_HOOK_RECENCY=days:N` (N >= 7) or `minutes:N` (N >= 60).
Anything lower or malformed falls back to the default `days:7`. It applies only to a
clean, pushed, non-live-cwd, non-AO linked worktree, and the owner-null lease relax in
`artifact_removal_verdict` requires clean + pushed + non-AO + idle >= max(caller
floor, 60 min), failing closed on an unreadable AO config. An active override is
written to `worktree_guard.log` and to the deletion-log line (`recency=<spec>`).
No config file, flag, or other script may lower the floor this way, apart from the
second override below.

**Second override (user decision 2026-10-22, "do worktrees not modified last 12hr"):**
`scripts/cleanup_worktrees.sh` (and nothing else besides the hook above) accepts the
env-only opt-in `DISK_MAGICIAN_WORKTREE_FLOOR_HOURS=N` (N >= 12), which lowers its
non-AO recency floor to N hours via `worktree_is_recently_active_minutes`. Lower or
malformed values (including `6` and zero-padded) fall back to the day floor; AO
worktrees keep 7 days. Every other gate still applies at any age: clean, no hidden
index state or ignored secrets, HEAD on main / gh-verified merged / live `origin` tip,
no live cwd, not locked, not AO-owned, unmeasurable recency preserved. An active
override is written to `worktree_guard.log` (audit-first; an unwritable log keeps the
day floor), the ledger line, and the deletion-log line (`recency=hours:N`).

**Measure recency, never proxy it.** The only sanctioned implementation is
`worktree_age_days` / `worktree_is_recently_active` from
`scripts/lib/worktree_recency.sh`. New code calls it; it does not re-derive
age. Two proxies are specifically banned because both were shipped here and
both were measured wrong against the live 340-worktree worldarchitect.ai
registry on 2026-07-26 (2 of 30 sampled read 20.4 days old when their newest
file was 12.8 days old — inside the protected window):

- `stat <wt>/.git` — for a linked worktree that is a one-line `gitdir:`
  pointer written once by `git worktree add`. It measures creation age.
- `stat <wt>` — a directory mtime only moves when a *top-level* entry is
  added or removed. Editing files deep in the tree never touches it.

Conversely, git metadata does NOT count as activity: `git status` rewrites
the index, and this repo's own triage runs `git status` on every candidate,
so counting it would make each run exempt the worktrees the previous run
identified. Content mtime is the signal; commit/checkout/reset/rebase all
rewrite working-tree files, so real work always appears there.

**Fail closed.** Cannot measure it → treat as active → preserve. A sweeper
that cannot prove a worktree is old must not touch it. Any new "is this
stale?" check must have a test asserting the unmeasurable case is protected
(`tests/test_worktree_recency.sh` case 5 is the pattern).

**Deleting is not the only way to lose a worktree.** Removing it while its
branch still holds unpushed commits, or while a shell/agent has it as cwd,
is the same incident with extra steps — see the triage ladder in
`scripts/worktree_hygiene.sh` (`classify_candidate`), which is the canonical
SAFE/NEEDS-REVIEW judgment. `--execute` still requires `WORKTREE_APPROVED=1`.


</details>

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

| Path | Read by | Contents |
|---|---|---|
| `reclaim/known-reclaim-dirs.md` | humans + any investigation | **the ledger**: cleaned roots (C), fast regrowers (D), growth vs floor (B), uncovered/needs-decision (A). Regenerate with `diskm reclaim-ledger` (`--stdout` previews) |
| `snapshots/disk_snapshot.json` | `diskm history`, `disk_status.py`, floor math | used/free + per-`monitored_dirs` sizes every `SNAPSHOT_INTERVAL`; coverage-gated (≥70%) |
| `ledger/topdown-5g.json` | `diskm history diff`, `growth-top10`, ledger freshness | ≥5 GiB buckets from a **complete** `diskm frontier` run; empty until one succeeds |
| `config/config.json` | config chain fallback | copy — see the trap below |

For a native history sample, run `diskm frontier --state-dir <runtime-state-dir>`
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
2. The snapshot, frontier-nightly, pressure-sweep, tmp-scratch, Claude-state,
   Codex-vacuum, and residual-drilldown templates use the installed `diskm`
   entry point. Other
   jobs still use **repo-root scripts** (`@REPO_ROOT@` substitution); inspect
   `diskm status --json` for their actual installed paths.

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
  scheduled sweep runs the individual-output pass on recognized generated
  files in managed build runs. Those files are judged by their own content
  age and ordered largest first, even if siblings are recent or protected.
  Parent holds cover their subtrees. A sibling-only hold does not hide another
  eligible file. Explicit per-path output cleanup uses
  `diskm scratch-sweep --outputs --path ABSOLUTE_FILE [--clean]`.
  `--large-files` limits this pass to files at least 10 MiB allocated. Ctime and directory times are
  change detection, not age: a candidate with any timestamp at or after the
  start of its walk is not eligible, staging re-walks it and defers it unless
  every entry's path, inode, mtime, ctime and size match the plan (so a
  hardlink rewritten mid-walk or a restored mtime defers it), and the staged
  and recovery checks still compare them with the persisted intent. Content is judged only from a complete walk; any
  unreadable path, device crossing or deadline defers the candidate and all its
  ancestors.
- **Completed builds.** For registered build runs, the hourly sweep uses
  `COMPLETED_BUILD_HOURS` after both verified completion and the last content
  change. Only a live or exited owner qualifies. The cleaner rechecks the
  receipt at staging, checks open files and working directories, and honors
  evidence holds. Linux requires an exited owner. An explicit stricter `--min-hours` wins. Allocate backups
  as evidence. Runs with Git metadata, protected files, or `backup` or `archive` in their bundle ID retain
  ordinary protection, as do evidence and abandoned runs.
- **Evidence run holds.** `diskm run --kind evidence` takes a `diskm-run:<id>`
  hold at launch. It releases the hold itself only when the child succeeds and
  the evidence was published or is under 10 MB; `producer_failed`,
  `handoff_required`, `handoff_failed` and killed runs leave it behind. The
  sweep reports such a run as `kept:protected-subtree:pr-evidence`, the label
  for every hold, whether or not a PR is involved. The hourly `diskm
  evidence-holds refresh` ends these holds: it streams the run to
  `<evidence_archive_uri>/runs/<date>/<repo>/<run>.tar.gz`, checks size and MD5,
  rechecks that the run did not change (`.git` contents are not compared), then releases the hold for the next
  expired sweep. Read `run_holds` in its output or the `evidence-run-holds`
  receipt; exit 75 means expired runs are still held, with a reason for each.
  Set `evidence_archive_uri` in the machine config to a `gs://` prefix in a
  bucket with public access prevention enforced, because raw runs hold logs and
  source. The `--publish-sanitized` destination is for sanitized single files
  only. Restore with `gcloud storage cat URI | tar -xzf - -C DIR`.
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
  (`diskm reclaim-ledger --read-existing`; regenerate separately only when needed
  with `diskm reclaim-ledger`; reading guide `docs/known-reclaim-dirs.md`) and the last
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
