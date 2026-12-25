# Disk Magician agent instructions

Keep `AGENTS.md` <= 200 lines and < 24,000 bytes (extract overflow detail into repo-local `.claude/skills/<name>/SKILL.md`), and keep `CLAUDE.md` and `GEMINI.md` directly symlinked to `AGENTS.md`. Edit `AGENTS.md` only; never replace either symlink with a copy.

## Primary goal — find and reclaim disposable agent-generated data

**Find the exact files and folders we can safely delete, show the evidence,
then reclaim the verified set when authorized.** Prioritize build and test
outputs, caches, finished-run logs, and completed scratch artifacts.

- **Find.** Check the whole requested Scratch volume, host temp, managed
  worktrees, and relevant roots from the machine's reclaim ledger and deletion
  history. Follow stale children inside mixed-age trees. Measure file content
  age, ignoring Git metadata as a worktree activity signal.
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

- Use the shared `diskm` dispatch for all disk operations. The packaged
  `disk-magician` name uses the same implementation. No hand deletion, ad-hoc
  cleaner, or second operational dispatcher. Use the canonical worktree
  cleaners and their existing approval and source-preservation checks.
- Start with parallel zero-`du` triage. Read `df`, fleet health on macOS, the
  existing reclaim ledger, and recent growth history. Read machine findings
  and recent deletion receipts. Check 7- and 30-day floors, bucket deltas,
  ledger freshness, and producer rate before a deeper walk. Use the fallbacks
  in the playbook when ledger coverage is missing. Qualify independent cleanup
  lanes in parallel subject to resource and ownership checks.
- Itemise every real directory at or above **100 MiB**, including equality,
  until each measured leaf is a file or a directory strictly below the limit.
  Measure Git, source, and session trees read-only. Report symlinks as link
  leaves. Name any unfinished path and mark coverage incomplete. Never infer
  that there are zero candidates from parent mtime or aggregate size.
- Default disposable cleanup uses the content-inactivity floor `CONTENT_FLOOR_HOURS` in `rust/src/time_windows.rs`. Every default time window is defined only in that file; scheduler templates, docs and other code refer to it and never restate a value.
  A lower floor must be explicitly selected for the invocation through a
  supported override. Use the canonical worktree recency helpers. Age by
  itself grants neither deletion authority nor proof of safe removal.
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
- Expired Scratch sweep (operator decision 2026-11-22, updated 2026-12-01;
  scheduled on the `EXPIRED_SWEEP_INTERVAL` cadence,
  `diskm scratch-sweep --expired --clean`):
  idle Scratch content is removed on a schedule, whatever the Scratch fill
  level. A registered-Scratch folder whose newest content is past the content
  floor (`CONTENT_FLOOR_HOURS`, including `evidence/` and `--kind evidence`
  runs) is removed whole unless a hold applies (live or unknown lease owner
  subject to the completed-build exception below,
  `evidence-holds.json` for active open PRs updated within `CONTENT_FLOOR_HOURS`
  plus manual holds, open files or working directories, or incomplete
  observation of that candidate itself). An unreadable candidate is kept as
  `deferred:incomplete` and never blinds unrelated candidates. During
  `--clean`, any repository inside the staged unit with unpushed commits on
  `HEAD` must push first (existing non-`main`/`master` branch, else
  `refs/heads/diskm-archive/<unit>-<short-sha>`) before removal; a missing
  remote or push failure blocks deletion and restores the unit as
  `deferred:restored:push-failed` (or `deferred:restore-blocked` on failure).
  Candidates are direct children of the Scratch root, run directories
  under `runs/<date>/<repo>/<run>`, direct children of registered shared
  containers and per-user Scratch Trash items (operator request 2026-12-16).
  For Trash only, keep the container and other users' items. Apply the content
  floor to the item's change time too and never push discarded repositories.
  Keep Linux restore metadata while the payload is present or staged.
  With no restore path, hold regular content within SESSION_STORE_FLOOR_DAYS.
  Shared containers include `tmp/`, `worldarchitect.ai/`, `mirrors/`, and
  `worldarchitect.ai/unknown/` (operator decisions 2026-11-26 and 2026-11-30),
  plus `evidence/` and nested `evidence/worldai2d/` (operator request
  2026-12-03). The machine config key `scratch_expired_candidate_containers`
  adds relative paths to these mandatory defaults. A nested path requires its
  parent to be registered explicitly. A recent or protected descendant blocks
  removal of the enclosing folder. Always check unrelated build outputs
  independently, even when their enclosing folder must stay.
  - **Individual disposable outputs (operator request 2026-12-20).**
    `diskm scratch-sweep --outputs` previews recognized generated media,
    compiled objects, caches and logs individually in managed Scratch build
    runs. Files use their own content age under `CONTENT_FLOOR_HOURS`; fresh
    siblings do not reset that age. Candidates are ordered by allocated size,
    largest first. Use `--path ABSOLUTE_FILE` to focus a preview and add
    `--clean` to apply. `--large-files` applies the same policy only to files
    of at least 10 MiB. The unscoped scheduled `--expired` run checks these
    files after directory expiry, even when a sibling remains fresh or held.
    Explicit `--expired --path` remains scoped to that directory. A hold
    protects its own subtree. A sibling-only hold does not block an unrelated
    stale file. Keep live-owner and lease checks, Git and source files,
    evidence, databases, archives, identity checks, hard links, open files and
    working directories protected.
  - **Evidence run holds.** On 2026-12-23 the operator asked for automatic offload
    and hold expiry. The idle limit and bucket rule below are implementation
    defaults, not operator decisions. `diskm run --kind
    evidence` leaves a `diskm-run:` hold when its child fails or its evidence is
    not published. The hourly `diskm evidence-holds refresh` archives each such
    run to `evidence_archive_uri`, verifies the object and then releases the
    hold, once its owner has exited, no active open PR links to it and it has been
    idle for `EVIDENCE_RUN_HOLD_HOURS`. The bucket must enforce public access
    prevention. A failed archive keeps the hold. Manual holds never expire.
  - **Completed builds.** The hourly sweep may release a verified completed
    build on Linux or macOS with an exited owner, or on macOS with a live owner,
    after both completion and content activity
    pass `COMPLETED_BUILD_HOURS`. Keep repositories, protected data and backup or archive runs
    on normal retention. Preserve open-file, cwd and evidence holds. Allocate
    backups as evidence.
  On macOS a real (not symlinked) `~/scratch` on the Data volume is a temporary
  root of the same hourly sweep, its direct children judged whole (operator
  decision 2026-12-13).
  - **Dirty-work scope, exactly:** uncommitted working-tree edits inside a
    stale Scratch candidate that is otherwise unheld are disposable, and
    committed Git state is disposable only after a verified remote push
    succeeds (2026-12-24). Leased runs follow their live-owner lease verdicts.
  - **Secrets:** the secrets rule covers credential stores outside Scratch's
    disposable namespace. Scratch is declared disposable; the job does no
    keyword or pattern routing for secrets.
  - **Machine-local safety rules:** the native cleaner reads none; protection
    is the verified registered-Scratch-root scope plus the holds above.
  - **Accepted residual risks:** (a) a repository outside Scratch or inside an
    unreadable directory that borrows objects from a Scratch clone.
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
  especially files over 10 MB, prefer authorized GCS storage. Verify that a
  Delete rule with age 7 applies to the object prefix using
  `gcloud storage buckets describe gs://BUCKET --format='json(lifecycle_config)'`. Soft-delete
  duration and link expiry do not establish the object lifetime. Leave bucket
  policy unchanged and exclude secrets.
  Verify the uploaded object's checksum and save its receipt or link
  before finishing the Scratch lease with `diskm scratch-finish`. If no
  qualifying destination is available, use the approved evidence route
   and report its retention limits.
  Use `diskm scratch-dir` for ad hoc scratch paths. Keep writes on the
  registered volume and preserve `.diskm-ballast`. Follow the playbook's
  pressure and LRU rules only for the requested scope. A usage target supplies
  neither approval nor an exception to the applicable safety checks.

## Before operating or changing Disk Magician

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
