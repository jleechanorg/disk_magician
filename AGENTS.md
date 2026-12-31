# Disk Magician agent instructions

## Land directly on origin/main and deploy

Jeffrey authorized direct landing for this repository on 2026-12-28. Do not
open a pull request or wait for a PR merge. This overrides the shared PR workflow.
Fetch `origin/main`, test the exact change and get two independent approvals
on that diff. Recheck the remote head and push a normal fast-forward to
`origin/main`. If main moved, refresh, retest and renew review. Never force push.

Whenever `origin/main` advances, immediately deploy the verified revision on
the Mac and `jeff-ubuntu` without asking, using
`scripts/deploy_native.sh --budget-bytes BYTES`. Verify each installed binary
and scheduled jobs. Report any blocked host separately.

Keep `AGENTS.md` <= 200 lines and < 24,000 bytes (extract overflow detail into repo-local `.claude/skills/<name>/SKILL.md`), and keep `CLAUDE.md` and `GEMINI.md` directly symlinked to `AGENTS.md`. Edit `AGENTS.md` only; never replace either symlink with a copy.

## Primary goal — find and reclaim disposable agent-generated data

**Find the exact files and folders we can safely delete, show the evidence,
then reclaim the verified set when authorized.** Prioritize build and test
outputs, caches, finished-run logs, and completed scratch artifacts.

- **Find.** Start a direct, read-only filesystem inventory on each host.
  Measure all requested mounts, temporary directories, Scratch, home,
  worktrees and other local storage. Never restrict discovery to the cleaner's
  registered paths, known suffixes, leases or last published ledger. Include
  large files, mixed-age trees and space that cannot be reclaimed.

- **Report.** Give exact paths, age, provenance, safety verdict, and estimated
  allocation. Distinguish allocated bytes from apparent size. Include largest
  files examined, any inaccessible frontier, and every omitted or unchecked
  class. A candidate cap, timeout, or directory-only pass makes that coverage
  partial. Flag stale ledger data separately. An explicit sample must say how
  many verdicts it deferred.
- **Reclaim.** Recheck exact eligible paths through the canonical cleaner and
  measure actual free space before and after with `df`. Record removals through
  the existing deletion log. Keep boundary cases visible with their hold reason.
  If requested, use `/history` for attribution.
  Missing history or a missing completion record does not block cleanup.
  A live human operator may authorize deletion of anything they choose by
  saying `DELETION APPROVED`; the approval is not limited to a previously
  qualified scope or paths listed alongside the phrase. This overrides cleaner
  holds. Record the approval in the cleanup receipt and use the canonical
  deletion/logging route. Path, mount, and command-safety validation still apply.
- **Editing policy is not deleting.** An operator request to edit this file, a
  skill, or a PR description authorizes that edit with the requested semantics.
  Make it without asking; the edit performs no cleanup, and any deletion stays
  a separate action under the rules above.

## Operating rules

Before cleanup, compare this checkout’s instructions and cleanup skills with
fetched `origin/main` and the installed revision. Report drift and apply current
operator decisions. A refusal is a diagnosis to investigate. Identify the exact
unit, check its age and recovery independently, resolve missing proof or stale
state, then preview again. Never widen scope to evade a hold. Use report totals,
timeouts and gaps for coverage. Only the displayed lists stop at 500 entries.

### Two layers for operator-directed cleanup

Identify the entity before age or pressure. A build inside a worktree belongs to that worktree. A worktree, repository or build
is never a bag of disposable files. Even an old screenshot inside a build
stays with the build. Independent captures in a loose evidence directory
can move or expire separately. If membership is unclear, report the gap.
**Four hours is the only age gate.** At exactly four hours since the newest
meaningful content change, perform the applicable recovery steps and reclaim
the whole unit. Ignore metadata-only changes. Younger units stay intact.
There is no 48-hour wait. Pressure never shortens the four hours.

**Do not wait for an owner.** Owner identity, release, acknowledgement,
approval files, producer exit, lease status and completion journals are not
eligibility requirements. A heads-up is informational. If content changes
during recovery, re-evaluate its age and refresh the backup before removal.

| Unit | Action at four hours |
| --- | --- |
| Reproducible build or cache | Apply the backup window below. Delete whole. A cache inside a worktree stays with the worktree. |
| Repository or worktree | Push required work to GitHub, creating a backup branch as needed. Verify remote recovery, then remove the whole tree. |
| Independent media or evidence | Use each file’s own mtime. Copy needed material to private GCS with seven-day retention from upload, verify it, then delete locally. |
| Mixed unit | Preserve code and evidence as applicable, then delete the unit atomically. |

From the floor through 48 hours inclusive, verify GCS or GitHub recovery before
deleting nonempty units. Afterward, only disposable material can expire directly.
Configure both thresholds in [the cleanup settings](docs/operator-playbook.md#cleanup-age-settings). Reuse existing
verified copies. Resolve failed backups without waiting for owner sign-off.
When in doubt about older files, use [diskm-backup](.claude/skills/diskm-backup/SKILL.md) before cleanup.
Explicit KEEP instructions and separately protected data remain in force.
These rules supersede conflicting cleanup guidance in skills and playbooks.
Target 200 GiB free on each host.

Private conversation history has a separate schedule: retain ordinary history
locally for 30 days. At expiry remove the local copy only after verified private upload.
Keep the GCS copy for 60 days from upload. No additional local waiting period.
Active sessions and protected stores stay intact.
Verify all needed worktree content, including LFS, ignored source, local refs and submodules. A push alone is
insufficient. Ignored files that tools recreate do not keep a clean worktree,
and its LFS objects stay in the shared `.git`. See the [emergency procedure](.claude/skills/diskm-emergency/SKILL.md)
for the exact-file protocol, recovery and limits of the installed implementation.

### Operating safeguards

- Use the shared `diskm` dispatch for cleanup. Direct read-only inspection is welcome. The packaged
  `disk-magician` name uses the same implementation. No hand deletion, ad-hoc
  cleaner, or second operational dispatcher. Use the canonical worktree
  cleaners. Report any runtime demand for owner approval as an implementation
  gap. Never fabricate approval or bypass the canonical deletion log.
- Measure actual allocated and apparent bytes with `df -kP`, `du`, file
  metadata and open-handle checks. Count hard links once per filesystem,
  distinguish APFS private bytes from shared extents, and never add a
  loop-mounted image to its own contents. Report both older bytes inside
  each entity and the distinct amount eligible as a complete unit.
- Run history and scheduler checks alongside direct inspection. Neither
  `diskm` nor a fresh history sample is required for a scan. Use the
  [attribution skill](skills/disk-root-cause/SKILL.md) for details.

- Itemise every real directory at or above **100 MiB**, including equality,
  until each measured leaf is a file or a directory strictly below the limit.
  Measure Git, source, and session trees read-only. Report symlinks as link
  leaves. Name any unfinished path and mark coverage incomplete. Never infer
  that there are zero candidates from parent mtime or aggregate size.
- The accepted four-hour minimum does not authorize early deletion or prove
  runtime support. `CONTENT_FLOOR_HOURS` in
  `rust/src/time_windows.rs` holds the shared runtime default. Keep those values
  there, use canonical worktree recency helpers, and report any implementation
  gap against the accepted minimum. Check exact scope and holds before action.
- Preserve secrets and unmeasurable paths. Back up dirty and unpushed work
  to GitHub before removing any repository or worktree. Prefer
  `diskm worktree-archive --push-only` or a verified remote push. Honor
  machine safety rules, mount identity, and preservation checks. Scoped
  amendments (2026-11-22, 2026-12-03, 2026-12-24) are below. Never delete
  `~/.codex/state*.sqlite`, `~/.codex/log`,
  `~/.gemini/antigravity-cli/conversations`, Claude auto-memory (`*/memory/*`
  and `MEMORY.md`), `*.sqlite*`/`*.db*`, or any conversation file within
  `SESSION_STORE_FLOOR_DAYS`. Never replace a mutable tool state root with a
  symlink to another live state root.
- Jeffrey’s Dec 30 scheduled cleanup exception covers verified Mach-O `.rcgu.o` compiler
  objects with incidental `.db` hashes only in whole
  builds at least four hours old. Real databases remain protected.
- Standing session-store retention (operator decisions 2026-12-03 and 2026-12-24; scheduled on
  the `SESSION_PRUNE_INTERVAL` cadence, `diskm session-prune --clean`):
  normally removes only regular files strictly older than `SESSION_STORE_FLOOR_DAYS`
  inside `.codex/sessions`, `.codex/sessions_archive`, `.claude/projects`,
  `.gemini/antigravity-cli/brain`, `.hermes/sessions`, and `.pi/agent/sessions`,
  prunes empty child directories, rejects `--min-days` below
  `SESSION_STORE_FLOOR_DAYS`, honors `evidence-holds.json` for every file, and
  preserves all protected paths above.
  The accepted redesign additionally requires 30 days local retention followed
  by 60 days in a private archive; this is a policy requirement, not evidence
  that the current session-prune implementation supports archival.
- Gemini generated artifacts (operator decision 2026-12-21) use
  `GEMINI_ARTIFACT_FLOOR_DAYS` only in the default session prune. Under
  `brain/<UUID>/.system_generated/` this covers numbered step outputs,
  task logs and generated step media listed in the operator playbook.
  Explicit `--min-days` restores the session floor for all files.
  Keep transcripts, scratch files and other stores on their normal schedule.
- The installed expiry job uses `EXPIRED_SWEEP_INTERVAL`, and pressure
  reclamation is a separate job. The native worktree archive uses
  the common content floor for every worktree. Its scheduler cadence does not set the cutoff.
  Read the [operator playbook](docs/operator-playbook.md#native-cleaner-boundaries)
  for actual cleanup units and differences from the requested policy.
  Do not assume a timer implements a new rule because this page changed.
- Inspect one candidate at a time. An unreadable item stays local without
  blocking other fully verified units. Preserve user Trash boundaries,
  restore metadata and shared containers. Check open handles to identify
  ongoing writes and verify the measured result of cleanup.

- Lossless compression of idle session logs (macOS `afsctool`; `ditto` needs `--noclone` and skips files over 20 MB) is an optional technique, never automatic deletion.
- Partial clones (`git clone --filter=blob:none`) may replace a duplicate checkout only after the same verify-before-delete proof as worktree removal.
- `~/project_worldai_2d/.git/worldai-assets` is protected shared assets and must never be cleaned. Manual preserves go in `evidence-holds.json` with a `manual:` prefix.
- Alert silence must be time-limited and must never suppress `pressure_unresolved` or CRITICAL guardian failures. Mac alert silence has been active since 2026-07-14; only Jeffrey can decide to unmute.

- Use [Scratch space](.agents/skills/scratch-space/SKILL.md) for all disposable work.
  Allocate worktrees with `diskm worktree-new`. Launch disposable writers through
  `diskm run` with one positive budget covering all workers and retries. Write
  only under the assigned `OUTPUT_ROOT`. Stop on refusal. Follow the linked
  evidence handoff before exit. Preserve `.diskm-ballast`. A usage target
  supplies no deletion authority or exception to safety checks.

## Before operating or changing Disk Magician

- Use [diskm](.agents/skills/diskm/SKILL.md) for cleanup and
  [disk-root-cause](skills/disk-root-cause/SKILL.md) for disk attribution.
  Use [scratch-space](.agents/skills/scratch-space/SKILL.md) when allocating
  disposable workspace or evidence.
- Read the applicable sections of the [operator playbook](docs/operator-playbook.md)
  for machine-local safety checks, state and ledger paths, approvals, and the
  origin/main landing and native deploy requirements. Check the installed
  entry point and scheduler receipts before claiming a job works. Disk-maintenance
  work may cross repositories under the standing authorization in the playbook.

## Rust migration production LOC budget

Across the redesign, cap net production growth at 20% from `aff5fa4d6e91fa7244ec4c20fe692b4af4e31340` (22,559 to at most 27,070). Keep the stricter limits below.

- Count all tracked production Rust under `rust/`, excluding comment-only lines. The 25,000-line ceiling includes the native `diskm run` launcher and its enforcement, lease and evidence handling (approved 2026-12-20). Keep unit test implementations under `rust/tests/`.
- Per-subsystem advisory budgets (non-blocking, summing to 25,000) are defined in `.github/scripts/check_loc_budget.js` and reported on every check without failing CI.
- Existing non-Rust non-generated production code may grow by at most 250 net lines per change compared with its pinned base. Production source additions and deletions both count. Exclude unit tests, fixtures, documentation and `.github` tooling.

To change either limit, update the policy and the shared values in `.github/workflows/loc-budget.yml` in the same reviewed change.
