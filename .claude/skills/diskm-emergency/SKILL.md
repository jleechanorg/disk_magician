---
name: diskm-emergency
description: Run emergency cleanup in parallel with ongoing work on Mac and jeff-ubuntu. Check cmux owners and run the capacity pass, then remove the oldest quarter of remaining eligible files and inspect outside roots.
---

# Emergency disk cleanup

Keep the caller’s main task running. Start a background lane for inventory and
qualification on each host, subject to available resources. Keep sends and
approval-dependent actions in the primary session. Track the workers through
completion. Do not ask anyone to pause or start a second fleet broadcast.

Resolve repository links from the real location of this file. Read the
[repository rules](../../../AGENTS.md), [canonical cleaner](../../../.agents/skills/diskm/SKILL.md),
[attribution procedure](../../../skills/disk-root-cause/SKILL.md) and
[operator playbook](../../../docs/operator-playbook.md). Use only the installed
`diskm` dispatcher for removal. Never install a scheduled job from this skill.

## Establish the target

Accept an optional integer percentage from 1 through 99. The explicit argument
takes precedence over `DISKM_EMERGENCY_FREE_PCT`, which defaults to 25 when
unset. Reject invalid input before sending messages or applying changes.
A target alone grants no deletion or messaging authority. Respect the operator’s
scope and any applicable approval for the same action, targets and outcome.

| Host | Temp root | Registered Scratch |
| --- | --- | --- |
| Mac | `/private/tmp` | `/Volumes/diskm-scratch` |
| `ssh jeff-ubuntu` | `/tmp` | `/home/jleechan/Scratch` |

Verify the registered path with `diskm scratch-dir` on each host. Verify root
identity and mount before every apply. Skip mismatches. For removal exclude the Mac user
temp directory, home caches, session stores and every other root.

Run `df -kP "$root"` for each root. Use the capacity and available columns
in KiB. A root meets the goal when `available * 100 >= capacity * percent`.
Check each root independently. A healthy sibling never ends the other sweep.
Refresh both after each deletion because APFS free space is shared and the
Linux Scratch image consumes root space. Never add their free-space deltas.

## Establish who is using each path

1. Read fleet health, existing reclaim reports, recent deletion receipts and
   growth history. Inventory all windows with `cmux tree --all --json`.
2. Before classifying or contacting each terminal, capture full history headlessly.
   Read deep history first, then the last 15 lines. Never select or focus a surface.
   Follow the shared two-sample rule before making an idle judgment.

   ```bash
   cmux capture-pane --workspace "$ws" --surface "$sf" --scrollback --lines 1500
   ```

3. When authorized, ask every verified live agent prompt once. Skip shells,
   browsers, drafts, dialogs, the caller and ambiguous targets. Do not force
   input. Send one line and one Enter, then recapture to confirm acceptance.
   If the exact text stays in a busy Codex composer showing `tab to queue message`, use Tab once to queue it. Never resend blindly. Check for replies again before deletion.

   ```bash
   cmux send --workspace "$ws" --surface "$sf" "Keep working. Which exact paths and processes on Mac or Ubuntu must I preserve? Reply here without deleting anything." &&
     cmux send-key --workspace "$ws" --surface "$sf" enter
   ```

4. On both hosts correlate replies, workspace paths, SSH and tmux panes with
   process working directories, command arguments, open files and lease records.
   Keep absolute paths intact. Inspect probe errors and avoid logging secrets.
   An unreadable surface is unverified. Silence or a missing owner never proves
   inactivity. Preserve anything whose use remains uncertain.

   ```bash
   set -o pipefail
   lsof -nP -Fpcn | awk '/^n\// {print substr($0,2)}'
   ```

5. Normalize paths separately on each host, including the Mac /tmp alias.
   Preserve the union of reported and observed use throughout this run.
   Reject equality and overlap in **both directions**, comparing path components.
   An open file protects itself and blocks removal of its parent as a unit.
   Check its siblings individually.

## Preserve media and evidence with GCS when retention is uncertain

When a media or evidence file might be worth keeping but its local owner,
retention need, or regeneration path is unclear, prefer a verified private GCS
copy before considering local cleanup. Uncertainty is a reason to preserve the
file and check with its owner, not permission to upload it. Upload only content
explicitly authorized for sharing and reviewed as sanitized. Never upload
credentials, session data, private prompts, user data, or material whose
sensitivity is unknown. If sanitization or authorization is unclear, keep the
source in place and report it as held.

- Use `gs://wa-test-evidence/agent-evidence-7d/<repo>/<unique-run>/` for
  temporary evidence. First verify that the bucket's lifecycle configuration
  has a `Delete` rule with age `7` matching `agent-evidence-7d/` using
  `gcloud storage buckets describe gs://wa-test-evidence --format='json(lifecycle_config)'`.
  Soft-delete duration and link expiry do not prove the object lifetime. Do
  not change bucket policy or access.
- Upload each individually authorized sanitized file with a unique object name
  and create-only semantics, for example
  `gcloud storage cp --if-generation-match=0 "$file" "$object"`. Refuse an
  existing destination. Do not recursively upload a candidate, a whole media
  directory, a checkout, or an evidence bundle whose contents have not each
  been reviewed.
- Verify the uploaded object's size and checksum against the local file, then
  read back that exact `object#generation` and match SHA-256 and size. Record the
  object URI with generation, byte size, and checksum in the durable run
  receipt before any local cleanup. If upload or verification fails, keep the
  local source and its hold. Do not claim a verified handoff.
- Use the normal per-run evidence route for retained evidence. Aggregate every
  output, retry, and media frame when deciding how much temporary evidence a
  run creates. Use GCS for temporary evidence when authorized even when one
  file is small. Never let uncertainty about destination justify uploading
  unsanitized data.
- After a verified handoff, qualify and remove only the exact source path
  through the single-path canonical cleaner below. Refresh owner, open-file,
  lease, hold, age, and approval checks immediately before applying. The GCS
  copy does not grant local deletion authority or override a hold.
- For new producers check the installed dispatcher with `diskm run --help`.
  The managed launcher is deployed separately from this skill. If unavailable,
  report the missing capability and leave the producer unstarted. Never bypass
  a refusal. For one reviewed, sanitized output use
  `diskm run --repo "$PWD" --purpose "$purpose" --kind evidence --budget-bytes "$bytes" --publish-sanitized "$relative_file" -- COMMAND ...`.
  Give the producer the assigned `OUTPUT_ROOT`. The relative path must name
  the selected file beneath that root. Check the handoff and finish receipts.
  The launcher owns lease closure. Never finish a held run manually or treat
  one verified file as proof of a multi-file transfer.

## Qualify and apply one target at a time
Use the configured content floor. Compare `diskm time-windows` with
[time_windows.rs](../../../rust/src/time_windows.rs). Report discrepancies and
keep the installed floor unless a per-run override is authorized.

- Inventory complete canonical directory and individual-output candidates
  under the four roots. Follow the registered containers and run layout in
  AGENTS.md. Apply per-file age and size ranking to recognized disposable
  outputs inside mixed-age build runs. Preserve hidden infrastructure, ballast,
  unsafe paths, links across boundaries, other owners, shared files, active or
  unknown leases, holds and live work.
- Check descendants for databases, memory, sessions, secrets, PR evidence,
  dirty or unpushed repositories and dependent worktrees. Keep any match or
  incomplete check. An expired sweep alone does not enforce these exclusions.
- Verify GitHub archive refs by remote readback and HEAD ancestry. Keep any
  unverified worktree. Report missing backups separately from successful pushes.
- After capacity reclamation, freeze a complete inventory per host. `N` counts
  eligible unused build outputs and completed managed temp files from matching
  `diskm` modes. Report unmanaged and ordinary temp files as excluded.
  Count each regular file once per device/inode. Gaps, unchecked paths or truncation stop that
  host's pass. Select `floor(N/4)`, oldest mtime then normalized path. Keep that
  list fixed. Hold failed rechecks without substitution. Report selected, removed
  and withheld counts.
- Create and retain one manifest per selected file using
  `diskm scratch-manifest --before-epoch CUTOFF --path ABS` with preview cutoff,
  adding `--root system-tmp` for managed temp. Check device, inode, size, mtime_ns,
  and ctime_ns against inventory. Pin the manifest SHA-256 at creation. Keep
  manifest and separate resume file outside both roots. Recheck identity and digest, then apply
  its relative path with `diskm scratch-target-apply --manifest FILE --manifest-sha256 SHA
  --resume-state STATE --target-used-bytes 1 --path REL`. Resume an interrupted
  checkpoint without `--path` or a new manifest. Any mismatch or missing receipt
  withholds the slot. Never re-freeze, substitute or delete a directory here.
  Run the pass even when the capacity target was met.
- For capacity, rank directories by oldest newest regular-file mtime, ignoring
  Git metadata, and individual outputs by allocated size descending. Do not rank
  by parent mtime. Report incomplete or truncated coverage.
- In addition, use `diskm` read-only scans to inventory relevant reclaimable
  files and directories outside the four cleanup roots, including configured
  home and repository roots. Report them with age, apparent and allocated size,
  and holds. This discovery does not authorize removal outside the four roots.
- For each remaining unit, refresh use, age, holds, path identity, concurrent
  cleaner state and free space. Stop the capacity pass on roots meeting the goal.
  Never run overlapping cleaners. Set `kind` to `scratch` or `system-tmp`.
  Require a nonempty validated absolute path in `candidate`. Preview the
  **single path** and require it to be the sole eligible file (or sole would-remove unit), with
  complete coverage and no deferral.
- Select one mode per candidate. For a managed temp file, require a completed
  lease and use the non-expired mode in both passes. Never retry a rejected
  file as a directory. Reserve directory mode for the capacity pass only.

  ```bash
  case "$type" in
    temp-file) mode=(--root system-tmp) ;;
    build-output) mode=(--outputs) ;;
    directory) mode=(--expired --root "${kind:?}") ;;
    *) exit 1 ;;
  esac
  diskm scratch-sweep "${mode[@]}" --path "${candidate:?}"
  ```

- Recheck approval and all conditions after preview. Only the capacity pass
  appends `--clean` to the exact preview. For the quarter use only the pinned
  manifest above. Verify receipt, deletion log, absence and `df -kP "$root"`.
  Stop on uncertain outcomes. Record confirmed refusals and continue only
  with independent candidates. Follow the repository
  override procedure for applicable live `DELETION APPROVED` instructions,
  recording scope in the receipt. Never bypass mount or command safety.
  Check Linux discard and configured trim status if root space lags.

## Report
Write a dated `~/roadmap/` report with contacts, replies, unverified surfaces,
exclusions, root capacity before/after, logged bytes removed, goal status,
shortfall cause, and concurrent writes separate from logged removals.
