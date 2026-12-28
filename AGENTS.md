# Disk Magician agent instructions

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
  If the operator requires `/history`, require positive same-lane evidence of
  completed or abandoned work. Missing or inconclusive history keeps the path.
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

### Two layers for operator-directed cleanup

Identify the entity before age or pressure. A build inside a worktree belongs to that worktree. A worktree, repository or build
is never a bag of disposable files. Even an old screenshot inside a build
stays with the build. Independent captures in a loose evidence directory
can move or expire separately. If membership is unclear, report the gap.
Use `CONTENT_FLOOR_HOURS` in `rust/src/time_windows.rs` as the default.
The operator rules below do not imply the running cleaner supports each case.

| Unit | Younger, only under pressure | At or beyond cutoff |
| --- | --- | --- |
| Finished disposable build | Reclaim whole after the completed-build minimum | Reclaim whole |
| Clean worktree, no local changes | Verify its commit on GitHub, then remove whole after `CLEAN_WORKTREE_FLOOR_HOURS` | Same GitHub proof and whole removal |
| Independent media or evidence | Verify a private GCS copy before removing the exact file | Expire disposable files individually by mtime |

Use newest meaningful content for atomic units. Never remove their children
independently. A fresh sibling cannot refresh unrelated loose evidence.
For held files, authorized sanitized backup is possible without local removal.
Open use, uncertain ownership, explicit KEEP, protected data and open reviews
preserve local material under both layers. Verify all needed worktree content,
including ignored source, local refs and submodules. A push alone is
insufficient. Ignored files that tools recreate do not keep a clean worktree,
and its LFS objects stay in the shared `.git`. See the [emergency procedure](.claude/skills/diskm-emergency/SKILL.md)
for the exact-file protocol, recovery and limits of the installed implementation.

### Operating safeguards

- Use the shared `diskm` dispatch for cleanup. Direct read-only inspection is welcome. The packaged
  `disk-magician` name uses the same implementation. No hand deletion, ad-hoc
  cleaner, or second operational dispatcher. Use the canonical worktree
  cleaners and their existing approval and source-preservation checks.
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
- Default disposable cleanup uses the content-inactivity floor `CONTENT_FLOOR_HOURS` in `rust/src/time_windows.rs`. Keep numeric defaults in that file.
  Clean worktrees default to `CLEAN_WORKTREE_FLOOR_HOURS`. Any other lower
  floor must be explicitly selected for the invocation through a supported override. Use the canonical worktree recency helpers. Check exact scope and holds before applying a change.
- Preserve live or unknown owners, active leases, open files, live working
  directories, AO-owned worktrees, secrets, unmeasurable paths, dirty or
  unpushed work, and evidence still referenced by an open PR. Never delete
  code repositories or worktrees without pushing unpushed commits to `origin`
  first; push failures block deletion. Prefer `diskm worktree-archive
  --push-only` or a verified remote push before removing any worktree. Honor
  machine safety rules, mount identity, and preservation checks. Scoped
  amendments (2026-11-22, 2026-12-03, 2026-12-24) are below. Never delete
  `~/.codex/state*.sqlite`, `~/.codex/log`,
  `~/.gemini/antigravity-cli/conversations`, Claude auto-memory (`*/memory/*`
  and `MEMORY.md`), `*.sqlite*`/`*.db*`, or any conversation file within
  `SESSION_STORE_FLOOR_DAYS`. Never replace a mutable tool state root with a
  symlink to another live state root.
- Standing session-store retention (operator decisions 2026-12-03 and 2026-12-24; scheduled on
  the `SESSION_PRUNE_INTERVAL` cadence, `diskm session-prune --clean`):
  normally removes only regular files strictly older than `SESSION_STORE_FLOOR_DAYS`
  inside `.codex/sessions`, `.codex/sessions_archive`, `.claude/projects`,
  `.gemini/antigravity-cli/brain`, `.hermes/sessions`, and `.pi/agent/sessions`,
  prunes empty child directories, rejects `--min-days` below
  `SESSION_STORE_FLOOR_DAYS`, honors `evidence-holds.json` for every file, and
  preserves all protected paths above.
- Gemini generated artifacts (operator decision 2026-12-21) use
  `GEMINI_ARTIFACT_FLOOR_DAYS` only in the default session prune. Under
  `brain/<UUID>/.system_generated/` this covers numbered step outputs,
  task logs and generated step media listed in the operator playbook.
  Explicit `--min-days` restores the session floor for all files.
  Keep transcripts, scratch files and other stores on their normal schedule.
- The installed expiry job uses `EXPIRED_SWEEP_INTERVAL`, and pressure
  reclamation is a separate job. The native worktree archive uses
  `CLEAN_WORKTREE_FLOOR_HOURS` for a worktree with no local changes and the
  content floor for the rest. Its scheduler cadence does not set the cutoff.
  Read the [operator playbook](docs/operator-playbook.md#native-cleaner-boundaries)
  for actual cleanup units and differences from the requested policy.
  Do not assume a timer implements a new rule because this page changed.
- Inspect one candidate at a time. An unreadable item stays local without
  blocking other fully verified units. Preserve user Trash boundaries,
  restore metadata and shared containers. Never mutate a different owner’s
  files or treat absence of a process alone as permission to delete.

- Lossless compression of idle session logs (macOS `afsctool`; `ditto` needs `--noclone` and skips files over 20 MB) is an optional technique, never automatic deletion.
- Partial clones (`git clone --filter=blob:none`) may replace a duplicate checkout only after the same verify-before-delete proof as worktree removal.
- `~/project_worldai_2d/.git/worldai-assets` is protected shared assets and must never be cleaned. Manual preserves go in `evidence-holds.json` with a `manual:` prefix.
- Alert silence must be time-limited and must never suppress `pressure_unresolved` or CRITICAL guardian failures. Mac alert silence has been active since 2026-07-14; only Jeffrey can decide to unmute.

- Allocate worktrees via `diskm worktree-new`. Launch disposable builds, tests,
  renders and agent workers through `diskm run --repo "$PWD" --purpose
  "$purpose" --kind build --budget-bytes "$bytes" -- COMMAND ...` when the
  installed dispatcher supports it. Give workers and retries one explicit
  positive shared budget, use the assigned `OUTPUT_ROOT` in every output flag,
  and stop the launch if allocation fails. Until `diskm run` is installed,
  check available space and retain a `diskm scratch-new <repo> <purpose>
  --kind build` producer lease for each independent job. Verify the lease has
  a live producer and resolves to the registered Scratch mount. Export
  `OUTPUT_ROOT` and install an exit trap before starting. Stop owned helpers,
  await child exit and evidence handoff, then finish the lease as completed or
  abandoned on failure. Publish
  evidence that must survive cleanup through the durable evidence route. Pass
  each leased output path explicitly to workers and tools. Do not let them
  fall back to home-directory or OS temporary paths. For temporary evidence,
  especially files over 10 MB, prefer authorized GCS storage. Verify privacy separately from lifecycle. Verify that a
  Delete rule with age 7 applies to the object prefix using
  `gcloud storage buckets describe gs://BUCKET --format='json(lifecycle_config)'`. Soft-delete
  duration and link expiry do not establish the object lifetime. Leave bucket
  policy unchanged and exclude secrets.
  Upload the exact reviewed immutable bytes and verify a generation-pinned readback.
  Verify the uploaded object's checksum and save its receipt or link
  before finishing the Scratch lease with `diskm scratch-finish`. If no
  qualifying destination is available, use the approved evidence route
   and report its retention limits.
  Use `diskm scratch-dir` for ad hoc scratch paths. Keep writes on the
  registered volume and preserve `.diskm-ballast`. Follow the playbook's
  pressure and LRU rules only for the requested scope. A usage target supplies
  neither approval nor an exception to the applicable safety checks.

## Before operating or changing Disk Magician

- Whenever `origin/main` advances, reinstall that verified revision on the Mac and `jeff-ubuntu` without asking, then verify both installed binaries and scheduled jobs.

- Use [diskm](.agents/skills/diskm/SKILL.md) for cleanup and
  [disk-root-cause](skills/disk-root-cause/SKILL.md) for disk attribution.
  Use [scratch-space](.agents/skills/scratch-space/SKILL.md) when allocating
  disposable workspace or evidence.
- Read the applicable sections of the [operator playbook](docs/operator-playbook.md)
  for machine-local safety checks, state and ledger paths, approvals, and the
  lightweight PR, package-sync, and deploy requirements. Check the installed
  entry point and scheduler receipts before claiming a job works. Disk-maintenance
  work may cross repositories under the standing authorization in the playbook.

## Rust migration production LOC budget

The Rust migration's agreed maximum is **25,000 production lines, not counting Rust comment-only lines** (raised by operator approval on 2026-12-20 for the native `diskm run` launcher and its enforcement, lease, and evidence handling) across tracked Rust source files anywhere under the rust directory. Unit test implementations belong under rust/tests. Other tracked production sources there count toward the existing-code net-growth budget.

- Rust production may not exceed 25,000 lines, not counting comment-only lines.
- Per-subsystem advisory budgets (non-blocking, summing to 25,000) are defined in `.github/scripts/check_loc_budget.js` and reported on every check without failing CI.
- Existing non-Rust non-generated production code may grow by at most 250 net lines per pull request compared with the PR base. Production source additions and deletions both count. Unit tests, test fixtures, documentation, `.github` tooling, and the generated `src/disk_magician/` package mirror are excluded.

To change either limit, update the policy and the shared values in `.github/workflows/loc-budget.yml` in the same reviewed change.
