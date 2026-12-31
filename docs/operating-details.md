# Disk Magician operating details

[AGENTS.md](../AGENTS.md) sets policy. This companion retains operational requirements, exceptions and development limits.

## Recovery at four hours

| Unit | Action |
|---|---|
| Whole build or cache | Apply the backup window, then remove whole. Keep nested caches with their worktree. |
| Repository or worktree | Push required work to GitHub, creating an archive branch as needed. Verify complete recovery before removing the tree. |
| Independent evidence or media | Use each file’s own mtime. Copy needed files to private GCS for seven days from upload, verify and then remove locally. |
| Mixed unit | Preserve both code and evidence as applicable, then remove the entire unit atomically. |

Use the [cleanup settings](operator-playbook.md#cleanup-age-settings). Reuse verified copies.
Keep shared LFS objects in the common Git directory. Missing history or completion records alone never prevent cleanup.

## Measurement

Flag stale ledger data separately. Mark capped, timed-out or directory-only coverage partial.
Name inaccessible and unchecked classes. For an explicit sample, state the number of deferred verdicts.

Use report totals, timeouts and coverage gaps. The 500-entry limit applies only to display. For exact-file recovery use the [emergency procedure](../.claude/skills/diskm-emergency/SKILL.md).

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
  [attribution skill](../skills/disk-root-cause/SKILL.md) for details.

- Itemise every real directory at or above **100 MiB**, including equality,
  until each measured leaf is a file or a directory strictly below the limit.
  Measure Git, source, and session trees read-only. Report symlinks as link
  leaves. Name any unfinished path and mark coverage incomplete. Never infer
  that there are zero candidates from parent mtime or aggregate size.
- The accepted four-hour minimum does not authorize early deletion or prove
  runtime support. `CONTENT_FLOOR_HOURS` in
  `archive/rust/src/time_windows.rs` holds the shared runtime default. Keep those values
  there, use canonical worktree recency helpers, and report any implementation
  gap against the accepted minimum. Check exact scope and holds before action.

## Protections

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
  Read the [operator playbook](operator-playbook.md#native-cleaner-boundaries)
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

## Development

Keep `AGENTS.md` <= 200 lines and < 24,000 bytes (extract overflow detail into repo-local `.claude/skills/<name>/SKILL.md`), and keep `CLAUDE.md` and `GEMINI.md` directly symlinked to `AGENTS.md`. Edit `AGENTS.md` only; never replace either symlink with a copy.

- Use [Scratch space](../.agents/skills/scratch-space/SKILL.md) for all disposable work.
  Allocate worktrees with `diskm worktree-new`. Launch disposable writers through
  `diskm run` with one positive budget covering all workers and retries. Write
  only under the assigned `OUTPUT_ROOT`. Stop on refusal. Follow the linked
  evidence handoff before exit. Preserve `.diskm-ballast`. A usage target
  supplies no deletion authority or exception to safety checks.

## Before operating or changing Disk Magician

- Use [diskm](../.agents/skills/diskm/SKILL.md) for cleanup and
  [disk-root-cause](../skills/disk-root-cause/SKILL.md) for disk attribution.
  Use [scratch-space](../.agents/skills/scratch-space/SKILL.md) when allocating
  disposable workspace or evidence.
- Read the applicable sections of the [operator playbook](operator-playbook.md)
  for machine-local safety checks, state and ledger paths, approvals, and the
  origin/main landing and native deploy requirements. Check the installed
  entry point and scheduler receipts before claiming a job works. Disk-maintenance
  work may cross repositories under the standing authorization in the playbook.

## Production code budget

[AGENTS.md](../AGENTS.md#production-code-budget) sets a hard ceiling of 1,000 production
lines for the entire release. The count includes Rust, other languages, launchers,
embedded code, helper scripts, installer and runtime maintenance logic. Count each
physical line, including blank lines and a final unterminated line. Preserve the
existing exclusion for Rust lines whose first non-whitespace characters are `//`.
Keep unit and integration test implementations under `rust/tests/`.

Exclude inactive archived material, documentation, tests, fixtures and CI-only tooling.
An exclusion applies only while the material is outside the runtime. Review the build
graph, installed helpers, skill scripts and scheduled commands for misplaced code.
Do not package code from excluded paths. A small wrapper that still calls the old
runtime fails the design regardless of its line count.

Separately, net non-Rust production growth per change may not exceed 250 lines.
This is an additional constraint within the 1,000 lines, never an extra allowance.
The absolute total applies even when a change shrinks an oversized tree.

Use the [CI workflow](../.github/workflows/loc-budget.yml) and its
[checker](../.github/scripts/check_loc_budget.js) on the exact revision.
Before deployment run `node .github/scripts/check_loc_budget.js BASE HEAD --release`
with the actual Git revisions. The ordinary check reports tracked source size and
flags known legacy dependencies. Release mode rejects them. A policy or documentation
change cannot make a legacy installation eligible. Even when the static check
passes, require the clean-install and zero-execution evidence in E1.

A change to the limits requires an explicit operator decision and matching policy,
checker, tests and workflow in the same reviewed change.
