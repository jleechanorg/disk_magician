---
name: diskm-emergency
description: Run emergency cleanup in parallel with ongoing work on Mac and jeff-ubuntu. Check cmux owners and remove eligible temp and Scratch directories oldest first until each filesystem has 25% free or candidates run out.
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
identity and mount before every apply. Skip mismatches. Exclude the Mac user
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
   A file open inside a candidate protects its entire parent unit.

## Qualify and apply one directory at a time

Use the configured content floor. Compare `diskm time-windows` with
[time_windows.rs](../../../rust/src/time_windows.rs). Report discrepancies and
keep the installed floor unless a per-run override is authorized.

- Inventory only complete, canonical whole-directory candidates under the four
  roots. Follow the registered containers and run layout in AGENTS.md. Preserve
  hidden infrastructure, ballast, unsafe paths, links across boundaries, other
  owners, shared files, active or unknown leases, holds and live work.
- Check descendants for databases, memory, sessions, secrets, PR evidence,
  dirty or unpushed repositories and dependent worktrees. Keep any match or
  incomplete check. An expired sweep alone does not enforce these exclusions.
- Order units by oldest newest regular-file modification time, ignoring Git
  metadata only for ranking. Break ties by absolute path. Do not use parent
  mtime. Record incomplete or truncated coverage.
- For each remaining unit, refresh use, age, holds, path identity, concurrent
  cleaner state and free space. Stop on that root as soon as it meets the goal.
  Never run overlapping cleaners. Set `kind` to `scratch` or `system-tmp`.
  Require a nonempty validated absolute directory in `candidate`. Preview
  the **single path** and require it to be the only would-remove entry, with
  complete coverage and no deferral.

  ```bash
  diskm scratch-sweep --expired --root "${kind:?}" --path "${candidate:?}"
  ```

- Recheck the same conditions and approval immediately before applying.
  Use identical age options for both calls. Never drop the path filter.
  Run only the following apply for that candidate, then remeasure.

  ```bash
  diskm scratch-sweep --expired --root "${kind:?}" --path "${candidate:?}" --clean
  df -kP "$root"
  ```

- Check the terminal receipt, deletion log and path absence. On refusal record
  the reason and continue with independent candidates. Follow the repository
  override procedure for applicable live `DELETION APPROVED` instructions,
  recording scope in the receipt. Never bypass mount or command safety.
  Check Linux discard and configured trim status if root space lags.

## Report

Write a dated report in `~/roadmap/` and return counts of contacts, replies
and unverified surfaces, exclusions, per-root before/after capacity, logged
bytes removed or none, and whether the goal was met. Name any shortfall and
its cause. Keep concurrent writes separate from logged removals.
