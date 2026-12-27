---
name: disk-root-cause
description: Use when a user asks why a disk is filling, what uses its capacity, what grew over time, or what can be safely reclaimed.
---

# disk-root-cause — forensic attribution skill

When a user asks **why the disk filled up**, **what grew over a window**, or **where a specific bucket came from**, this skill is the entry point. It never assumes an answer; it pulls facts from this machine's snapshot history (`~/.disk_magician_backup`), never deletes anything without an explicit human OK, and prefers parallel-subagent fan-out to keep wall-clock bounded.

## Default first-use workflow

Follow this order before chasing individual directories:

1. Check the fleet with `diskm check-launchd-fleet`; report unhealthy or unknown collection first.
2. Read the existing per-host report with `diskm reclaim-ledger --read-existing`.
   It resolves `<state-repo>/reclaim/known-reclaim-dirs.md` through the existing
   state resolver (configured Mac `~/.disk_magician_backup`, Linux XDG state).
   This does not regenerate history. Missing, unreadable or stale is an explicit
   evidence gap, never "no growth". Preserve the report's partial/source warnings.
3. Use the existing history to report the floor and non-overlapping buckets;
   retain missing/invalid-floor findings rather than substituting a fresh scan.
4. Check current CPU/RAM/I/O and the existing resource gate. Only when suitable,
   run the bounded deeper audit; otherwise defer the scan, not the cheap ledger read:

```bash
diskm audit
```

Audit itself prints fleet health and the existing reclaim report synchronously
before starting any deeper lane. It never automatically regenerates the report;
`diskm reclaim-ledger --stdout` is a regeneration preview, not a read-existing alias.

The public `--granularity-gib` request remains accepted at or below 5 GiB for compatibility;
the scanner reports the requested value and its effective 100 MiB ceiling separately.
Every complete size inventory follows the 100 MiB leaf rule in CLAUDE.md:
recursively descend every real directory at or above 100 MiB, including Git
directories for read-only measurement, until leaves are files or directories
strictly under 100 MiB. Never follow symlinks; measure each link as a leaf. Any
access error, identity boundary, deadline, depth limit, or cross-device boundary
that prevents descent through a real directory at or above 100 MiB stays on the
unfinished frontier and makes coverage incomplete. Measurement does not change
deletion protections.

For mixed-age registered Scratch runs, fresh siblings do not make every
descendant fresh. Preview `diskm scratch-sweep --outputs` to inspect recognized
generated media, compiled objects, caches and logs by their own content age.
Candidates are ordered largest first by allocated size. Apply through the same
command with `--clean`, preserving producer, lease, Git, evidence, open-file
and working-directory checks. `--large-files` limits output cleanup to files
at least 10 MiB. Whole-directory expiration remains a separate pass.

This is the mandatory three-lane diagnostic. It launches in parallel:

1. top-down whole-disk accounting from physical/APFS capacity through itemised leaves;
2. coverage-validated snapshot deltas, so a coverage change cannot masquerade as physical growth; and
3. safe quick wins and obvious outliers, with cleanup commands still behind repository safety gates.

Read the whole report before drilling down. Keep permission/TCC denial, time budget, node budget, cross-device boundaries, APFS sibling allocations, purgeable estimates, and residual bytes as separate fields. The residual is an attribution gap: it is **not backup size and not reclaimable without evidence**.

The 900-second wall-clock cap is the infinite-process guard; live whole-volume runs on this host vary from about 6.5 minutes to more than 8 minutes under I/O load, so 480 seconds was empirically insufficient. Separately, the 100,000,000-record ceiling is a deliberately remote post-scan parser/ledger sanity guard (or a visited-path guard in the legacy fallback), not a normal coverage budget. GNU `du` stdout is spooled to a temporary file rather than retained in memory before that validation. The human-readable report must show the backend, records/paths processed, and this ceiling.

The displayed Data equation must use one accepted leaf ledger whose directory
leaves are strictly under 100 MiB and whose other leaves are individual files:
measured leaves + measured tail + purgeable estimate + residual = Data used.
Recursively itemise every real directory at or above 100 MiB. Never present a
larger directory as a terminal leaf. Access, identity, time, node, depth, and
cross-device limits stay on the named unfinished frontier and inside residual
rather than masquerading as measured leaves. An indivisible file of any size is
a separate file leaf. Never reuse an earlier parent observation. A hidden
measured-total equation does not validate the displayed leaves. Capture Data
used before and after the namespace walk; when it changes, report the residual
interval and mark the measurement non-atomic.

## System Residual Triage & `/private/var/dirs_cleaner` Protocol

When the residual gap (the unaccounted space between `df` used space and measured leaf buckets) exceeds **10 GiB**, do NOT assume the data is untraceable. Execute the deterministic system residual diagnostic:

```bash
./scripts/check_system_residual.sh
```

This inspects:
1. **`/private/var/dirs_cleaner`**: Staging directory used by Apple's `CacheDelete.framework/deleted_helper`. Look for accumulation resulting from Apple's `removefile()` API failing with `ENAMETOOLONG` (File name too long) when attempting to purge deeply-nested scratch paths.
2. **Unified System Logs**: `log show --predicate 'process == "deleted_helper" AND eventMessage CONTAINS "removefile error"' --last 7d` to confirm whether `deleted_helper` is repeatedly aborting its purge passes.

If `/private/var/dirs_cleaner` has accumulated staged content and `deleted_helper` is idle (`ps aux | grep deleted_helper` returns empty), safely remediate via:

```bash
./disk_magician.sh cleanup_dirs_cleaner --clean
```

This uses `find -delete` (fd-relative traversal) to delete staged batch contents cleanly, bypassing Apple's `removefile` path-length bug.

**Pair with** `disk_magician` skill (measurement + safe cleanup) and the `CLAUDE.md` / `AGENTS.md` in this repo (cross-repo authorization + never-delete list).

## When to use

Trigger when the user asks any of:
- "Why is my disk filling up"
- "What grew over the last day/week/month"
- "Find the minimum disk used in the last month" (floor)
- "Root cause the disk growth"
- "Show me the delta between then and now"
- "Reclaim X GB / how do I reclaim more" (skill is read-only forensics; safe-cleanup commands below)

A du -sh directory total answers only its aggregate size; whenever a full inventory or reclaimability claim is needed, descend every directory at or above 100 MiB.

## Hard rules (skill-wide)

1. **Never delete anything without explicit user OK.** Every deletion goes through `./disk_magician.sh <script> --clean`, `cleanup-ao-sessions.sh --drop-bak --days N`, etc. — never `rm -rf` directly. The repo's scripts encode mtime filters and the never-delete list.
2. **Never-delete list** (hard-stop): `~/.codex/sessions*`, `~/.codex/state*.sqlite`, `~/.codex/log`, `~/.claude/projects`. Never use destructive verbs on these paths. For measurement, descend each real directory at or above 100 MiB to the required leaves; a denied or unfinished descent is incomplete coverage, not a measured total.
3. **Symlink gotcha — always realpath-verify:** `~/.hermes_prod` and `~/.openclaw.bak` are symlinks to `~/.hermes`; `/tmp`, `/var`, `/etc` are volume-root symlinks to `/private/*`. Naive `du` over args triples-counts them. Use `du -P` (no-follow) and dedup by realpath when comparing totals.
4. **No VACATE-without-name.** When a user says "vacate / pause / stop the CI runners", there is **no** `ez-mac-runner` launchd job on this host — `ez-mac-runner-b-{1,2,3}` are GitHub Actions runner **processes** under `~/actions-runner/`. Stopping the wrong thing (e.g. `com.jleechanorg.disk-magician`) is harmless but accomplishes nothing; stopping the GH Actions runners pauses live CI. Always `launchctl list | grep <hint>` and `ps aux | grep <hint>` before any destructive action, and report the candidate names back to the user verbatim.
5. **Read-first, deduce-later.** Do not assert "X grew 5 GB" from one `du`; cross-check against snapshot history (a committed git repo on disk) and the live `df -k /System/Volumes/Data`. If two sources disagree, attribute honestly.
6. **Scope expansions are user-OK gates.** Tools like `bobthecow` style auto-remediators are NOT enabled. The skill recommends; the human runs.
7. **Honest attribution in final report.** If disk improved mid-analysis for reasons outside this session (concurrent sweepers, OS reclaims), say so explicitly. Never claim a delta whose source you didn't observe.

## Phase 0 — environment ground truth (always run)

```bash
# Cheap pre-analysis first; no history regeneration.
diskm check-launchd-fleet
diskm reclaim-ledger --read-existing
# Consult floors/buckets from existing history, then check the resource gate.
# Only on a suitable host: diskm audit (bounded deeper scans).

# Authenticate the data source
df -h /System/Volumes/Data
SNAP=~/.disk_magician_backup/snapshots/disk_snapshot.json
git -C ~/.disk_magician_backup log --oneline -1 -- "$SNAP" 2>/dev/null
python3 -c "import json,sys; d=json.load(open('$SNAP')); print('schema_version:', d.get('schema_version'), 'coverage:', d.get('snapshot_coverage_pct'))"
```

If `schema_version != 2`, the snapshot is pre-v2 (coverage inflates by parent/child double-count). Use `coverage_pct_raw_v1` from `snapshot_metadata` for trend continuity and note the inflation. Note: historical snapshots pre-dating 2026-07-21 used `backup/$(hostname -s)/disk_snapshot.json`; live snapshots use `snapshots/disk_snapshot.json` and `ledger/topdown-5g.json`.

## Phase 0.5 — consult prior memory & multi-agent history (structural floors & known gaps)

Before launching expensive live scans or attempting to account for large residuals or missing resources:

1. **Check documented structural floors:** Consult recent project memory files for documented floors (e.g., the 213.9 GiB TCC/SIP/Full-Disk-Access baseline from `feedback_2026-07-15` and `feedback_2026-08-21`, `MobileSync`, and `/System/Library` protected containers):
   ```bash
   ls -t ~/.claude/projects/*/memory/*.md 2>/dev/null | head -30 | while read -r f; do
     grep -iE 'tcc|sip|fda|213|residual|gap|mobilesync|attribution' "$f" >/dev/null && echo "  -> $f"
   done
   ```
    If documented memory explains a static residual (such as ~213.9 GiB protected under macOS TCC/SIP), cite the memory file as context, but **never assume MobileSync holds space without verifying `~/Library/Application Support/MobileSync/Backup`** (empirically confirmed 0 bytes on 2026-08-25).
    - **Worktree Accumulation Vector**: The dominant driver of cumulative unbudgeted disk growth is often hundreds of stale git worktrees (>7d) across multi-repo checkouts (`worldarchitect.ai`, `jleechanclaw`, etc.). Always check linked worktree recency and use `scripts/worktree_hygiene.sh` for the safe push-then-delete triage flow (sequential, not parallel).

2. **Multi-source `/history` search (mandatory coverage):**
   When investigating "who deleted X", "when did Y happen", or "what agent did Z", **searches MUST NOT be limited to Claude Code alone**. An incomplete search creates false negatives (e.g. 2026-07-27 incident where searching only Claude/Codex missed the sweep context, whereas full multi-agent search + frontier inventory diff resolved the mystery; see `feedback_2026-07-27_history_must_cover_agy_cursor.md`). Always execute parallel searches across all available sources (per `~/.claude/skills/history-search/SKILL.md`):
   - **Antigravity CLI / Transcripts (`~/.gemini`):** Search `~/.gemini/antigravity-cli/log/cli-*.log` and `~/.gemini/antigravity-cli/brain/*/system_generated/logs/transcript.jsonl` (and Dropbox exports `~/Library/CloudStorage/Dropbox/conversation-backups/antigravity/`).
   - **Cursor (`~/.cursor`):** Search `~/.cursor/prompt_history.json` and `~/.cursor/chats/`.
   - **Hermes (`~/.hermes`):** Query messages in SQLite via FTS5 (`~/.hermes/state.db`).
   - **Codex (`~/.codex`):** Query SQLite threads (`~/.codex/state_5.sqlite`) and session logs.
   - **OpenCode (`~/.local/share/opencode`):** Search `~/.local/share/opencode/storage/session_diff/`.
   - **Claude Code (`~/.claude`):** Search project memory `~/.claude/projects/*/memory/*.md` and session JSONL `~/.claude/projects/*/*.jsonl`.

3. **Snapshot inventory diff for deletions:**
   When investigating missing files, worktrees, or large reclaimed allocations, diff a recent full-inventory log (e.g., `~/Library/Logs/disk-magician-frontier.log` or snapshot ledger) against current disk state. Classify gone paths by bucket and temporal cluster to pinpoint the exact reclaim window.

## Worktree Removal Forensics — Admin Record Verification

When investigating vanished or deleted git worktrees, **never infer `git worktree remove` solely because a worktree is missing from `git worktree list --porcelain`** (`feedback_2026-07-27_git_worktree_missing_recheck_admin_dir.md`).
`git worktree list` is merely a point-in-time snapshot. When a worktree directory is deleted via manual `rm -rf` or an ad-hoc script, the git administrative metadata under `.git/worktrees/<name>/` remains intact until `git worktree prune` or `git gc` runs.

**Durable Verification Procedure:**
1. Check git administrative directory:
   ```bash
   ls -la "$(git rev-parse --git-dir)/worktrees/<name>/"
   cat "$(git rev-parse --git-dir)/worktrees/<name>/gitdir"
   ```
2. Interpret findings:
   - **Admin directory exists + working tree directory missing:** Deletion was **NOT** `git worktree remove` (which cleanly deletes the admin directory); it was manual `rm -rf` or unlinked deletion.
   - **Admin directory is gone:** Removal occurred through `git worktree remove` or `git worktree prune` / `git gc`. Check `git config --get gc.worktreePruneExpire` (e.g., `7.days.ago`) to see if opportunistic pruning is enabled.
   - **Check timestamps carefully:** Check the `gitdir` file mtime vs directory mtime. A recently updated admin directory mtime may reflect a subsequent recreation (e.g., `git worktree add *_recreated`), not the original deletion time.

## Worktree Recency & The 7-Day Protection Rule (Fail-Closed)

**A git worktree touched within the last 7 days is strictly PROTECTED.**
Recency MUST be measured directly from content, never approximated with proxies (`feedback_2026-07-27_worktree_recency_proxies_wrong.md`, PR #50):

- **Canonical helper:** Always source `scripts/lib/worktree_recency.sh` and call `worktree_age_days <path>` or `worktree_is_recently_active <path> [min_days]`.
- **Banned Proxies:**
  - `stat <wt>/.git`: In a linked worktree, `.git` is a one-line `gitdir:` pointer written once at `git worktree add` time. It measures creation age, not edit recency.
  - `stat <wt>`: Directory mtime only changes when top-level directory entries are added/removed. Edits deep in the tree leave it unchanged.
- **Single-Pass AWK Max Mtime:** `worktree_recency.sh` computes the max content mtime in a single-pass `find ... | awk` over non-pruned files (pruning `.git`, `node_modules`, `venv`, `.venv`, `__pycache__`), avoiding the SIGPIPE trap of `sort -rn | head -1` under `set -o pipefail`.
- **Fail-Closed Contract:** If a worktree cannot be walked, permissions are denied, or the find returns nothing, the helper prints `now` (age 0 = protected). Unknowns always resolve toward active/protected.

## mem0 & Qdrant Diagnosis Recipe (Launcher vs API Key)

When `Memory.from_config()` or `m.search()` fails with connection refused, Qdrant exceptions, or `mem0 unavailable`, **do NOT deduce that an API key is missing or invalid**. On this workstation, mem0 runs locally via FastEmbed + Ollama (no external embedder API key required). The root cause is almost always a launchd/launcher configuration or storage path issue (`feedback_2026-07-27_mem0_qdrant_diagnosis_recipe.md`).

Execute the mandatory 4-step diagnostic recipe:
1. **Network reachability probe:**
   ```bash
   lsof -nP -iTCP:6333 -sTCP:LISTEN
   curl -sS -m 3 http://127.0.0.1:6333/healthz
   ```
   If both fail, Qdrant is not running or not bound. Proceed to step 2.
2. **Inspect launchd status and error log:**
   ```bash
   launchctl print "gui/$(id -u)/ai.hermes.qdrant" | grep -E "state|runs|program|last exit"
   tail -30 ~/Library/Logs/ai.hermes.qdrant.err.log
   ```
   - If error shows `no usable Docker context after 60s, giving up` repeated: the launcher is attempting to use Docker when native Qdrant should be used. The fix is to configure `ai.hermes.qdrant.plist` to execute the native binary `/Users/jleechan/.local/bin/qdrant` directly with explicit `WorkingDirectory`, `KeepAlive=true`, and `ProcessType: Interactive`.
3. **Inspect runtime cwd and permissions:**
   Check stdout/stderr for `Failed to create snapshots temp directory` or `Read-only file system (os error 30)`. This occurs when launchd defaults cwd to `/var/empty`. Fix: Ensure `WorkingDirectory` is set to `/Users/jleechan/.local/share/qdrant/storage` and absolute paths are set in `config.yaml` (`storage_path` and `snapshots_path`).
4. **Inspect client helper API compatibility (mem0 2.x migration):**
   If Qdrant is healthy but helpers raise `Top-level entity parameters ... are not supported in search()`, update helper calls: mem0 2.x replaced `user_id=` with `filters={'user_id': ...}` for `m.search()` and `m.get_all()`.

## Phase 1 — floor + deltas (snapshot history)

`~/.disk_magician_backup` is a git repo. Every commit is a snapshot. The skill reads history with `git log --all` (+ reflog for orphaned commits per the 07-11 incident) and `git show <sha>:snapshots/disk_snapshot.json` (or `<sha>:ledger/topdown-5g.json` / `<sha>:backup/<host>/disk_snapshot.json` for legacy pre-migration commits).

**Floor precedence (hard):** primary floor = lowest `disk_used_kb` in the last
~14 commits to `ledger/topdown-5g.json`. Only use `disk_snapshot.json`
`disk_used_gb` mins when **coverage ≥ 70%** for that commit; ignore sub-70%
mins entirely (bogus floors). If the ledger has no commit within **48h**, state
ledger staleness and do not cite HEAD ledger buckets as current.

Three deltas, always reported:

| Window | Find | Compare to |
|---|---|---|
| **Last week** (7 d) | min ledger `disk_used_kb` (14-commit window) **or** min `disk_used_gb` with coverage ≥ 70% | live `df -k` |
| **Last month** (30 d) | same rule on longer `git log` window | live `df -k` |
| **All time floor** | min over reachable history with coverage ≥ 70% when using snapshots | live `df -k` |

Pull both `disk_used_gb` (denominator, in GiB — verified to use `1024*1024` divisor in `disk_snapshot.sh:200-201`) and `disk_free_gb`. Compute:

```
delta_used = used_now − used_min
delta_free = free_min − free_now
```

Per-directory delta: for each key in `directories`, `git show <floor-sha>` and `git show HEAD` give values in KB; decompress into attributable buckets (colima, /tmp, AO sessions, ~/projects, ~/projects_other, ~/.gemini, ~/.codex, ~/Library subdirs, etc.). For null keys under disk pressure (the `timeout_keys` field), substitute live `du -sk` and label as "live-measured substitute".

**Coverage caveat:** the `topdown_coverage` field (schema_version 2) embeds the frontier scanner's `~/.disk_magician_state/frontier_last.json` summary if <36h old — use `frontier_unfinished_count` and `residual_kb` to flag the unmapped tail and surface it honestly. Days where `snapshot_coverage_pct < 70%` get `WARNING: low_coverage`; treat those deltas as directional, not exact.

## Phase 2 — parallel-subagent fan-out (when scope demands it)

Single-pass `du` answers questions fast (<2 min). When the attribution crosses the boundary into "find everything growing in category X", fan out via /swarm:

| Lane | Fan-out scope | Sample prompt shape |
|---|---|---|
| **lane-audit** | Safe-safe-reclaim inventory across dev caches, worktrees, AO sessions, /tmp, ~/Library/Caches | "Estimate safe-delete inventory from <scope>. Run each cleanup in DRY-RUN. NEVER delete. Hand-rm forbidden. NEVER touch never-delete list." |
| **lane-history** | Snapshot-history growth attribution | "From git history `~/.disk_magician_backup`, identify top growers between <floor-sha> and HEAD; cross-check with live `du`. Cite commit SHAs." |
| **lane-tmp** | /private/tmp live holders vs orphan candidates | "du + lsof, list per-entry: size, mtime, tmux-holder-PID, safe-to-drop?" |
| **lane-colima** | Colima sparse-disk inflation + recovery sequence | "Baseline du ~/.colima; fstrim; measure delta. Stop sequence optional. NEVER docker prune -af." |
| **lane-frontier** | Run `diskm frontier --output-default` (900s cap) | Requires the 100 MiB descent default and retained leaf rows. If the scanner leaves a real directory at or above 100 MiB unexplored, report its path and incomplete coverage. |
| **lane-critic** | Adversarial reality-check on top claims | "Try to refute each finding by recomputing from raw data. Cite file:line." |

Fan-out rule: **single-writer per file**, `grep -n "agent(" <swarm-script>` cost-routed (haiku for mechanical, sonnet for analysis), staggered starts (rule 4 in `/swarm`), explicit `--model:` on every call. Adversarial verify ≥3 lenses before any actionable claim.

## Phase 3 — readout format (always)

```text
⚠ Limits: coverage < X% / timeouts / pinned-subtrees HELD
↘ FLOOR (last month): used=YGB / free=YGB @ <iso> (commit <sha>)
↘ FLOOR (last week):  used=YGB / free=YGB @ <iso> (commit <sha>)
↘ NOW (live df):      used=YGB / free=YGB (GiB, GiB; units confirmed)
↘ DELTA (30 d):       used_now − used_min = ±Y GB;    free_min − free_now = ±Y GB
↘ Per-bucket attribution:
  - colima: +X (sawtooth Y; what range over time)
  - /tmp: +X
  - AO sessions: +X (post-.bak-drop, mostly live)
  - ~/projects: +X
  - residual (unaccounted): X (frontalier scanner names these within 36h of first nightly run)
↘ Safe-cleanup recommendations (require explicit OK):
  - run A: cleanup_tmp.sh --clean (~X GB, low risk)
  - run B: VACATE_CI_RUNNERS_APPROVED — needs user to confirm GitHub Actions runner target
  - run C: ...
↘ Evidence / proofs (commit SHAs, snapshot JSON keys, df outputs, du numbers)
```

## 6-tier routine cleanup stack (canonical remediation)

When recommending or executing cleanups on this workstation, reference the canonical 6-tier routine cleanup stack (invoked via `./disk_magician.sh clean` or `./disk_magician.sh clean --routine`):

| Tier | Name | Target Paths & Action | Yield | Safety & Gating |
|---|---|---|---|---|
| **Tier 1** | Developer Caches & Temp | `cleanup_dev_caches.sh`, `cleanup_tmp.sh`, `cleanup_pr_scratch.sh`, `cleanup_llm_inspector.sh` | 3–15 GiB | Safe; rebuildable caches & >240min `/private/tmp` |
| **Tier 2** | Xcode & Simulators | `cleanup_xcode.sh` (`DerivedData` & simulator caches) | 10–50+ GiB | Safe; fully rebuildable build artifacts |
| **Tier 3** | Container VM & Docker | `cleanup_colima.sh` (Docker prune + in-VM `fstrim -av`) | 20–80+ GiB | Safe; preserves active containers & named volumes |
| **Tier 4** | Browser Sessions & Assets | `prune_aside_sessions.sh` (`~/.aside/u/*/sessions/` >7d/14d + dedup) | 10–30+ GiB | Safe; verifies no open process handles via lsof |
| **Tier 5** | Agent State & Logs | `cleanup_antigravity_brain.sh`, `cleanup_codex_db.sh`, `cleanup_supervisor_logs.sh`, `cleanup_uv_cache.sh` | 5–20 GiB | Safe; compaction of stale task logs (>=7d), SQLite vacuum & WAL truncation |
| **Tier 6** | Worktrees & Worktree Venvs | `cleanup_worktree_venvs.sh`, `cleanup_worktrees.sh` | 20–100+ GiB | **Safety-gated**: strictly enforces 7-day recency floor (`worktree_age_days >= 7`); requires `WORKTREE_APPROVED=1` |

## Additional cleanup-command catalogue (read-only — never auto-runs)

| Cmd | Use | Requires |
|---|---|---|
| `./scripts/cleanup_tmp.sh --clean` | >240min /tmp + agent scratch | Nothing (script dry-runs when defaults don't apply) |
| `./scripts/cleanup_dev_caches.sh --clean` (via `disk_audit.sh --clean`) | uv/pre-commit/cursor-agent/claude-cli caches | DISK_MAGICIAN_AUTO_CLEAN=1 |
| `user_scope/scripts/cleanup-ao-sessions.sh --drop-bak --days N` | .bak chains (post-6poe fix) | N chosen by caller |
| `./scripts/cleanup_colima.sh --clean` | Docker prune + fstrim (compresses host sparse disk) | Nothing (preserves running containers via docker prune semantics) |
| `./scripts/cleanup_worktrees.sh --clean` | Antigravity worktree GC | requires `WORKTREE_APPROVED=1` if plan targets stale; the 7-day floor is non-negotiable — see repo `CLAUDE.md` "Worktree 7-day rule" |
| `./scripts/cleanup_apfs_snapshots.sh --clean` | OS update snapshots >24h old | sudo (script silently fails without) |
| `cleanup-ao-sessions.sh --days 0` | Force ALL AO backups drop (aggressive) | User OK |
| `tmutil thinlocalsnapshots` | APFS local TM snapshots reclaim | sudo + user OK (impacts Time Machine reversibility) |

## Known traps (read this before answering)

1. **Snapshot coverage collapses under disk pressure** — biggest dirs go `null` (timeout). Plug with live `du -sk`. Cite both. (bead `jleechan-wsbk`.)
2. **`discover` times out at 120s with zero output** — fixed in v2 by mtime cache. Don't repeat the test; use `disk_frontier_scan.py --output-default` instead. (bead `jleechan-igr8`)
3. **`cleanup_tmp.sh` defaults to DRY-RUN despite header claiming otherwise** — header was fixed in v0.2.0 (commit `5341a6f`); callers still must pass `--clean`.
4. **Colima wedges with I/O errors when host disk hits 100%** — fstrim can't run; **must** `colima stop && colima start` first. 49.6→6.8 GB recovery verified live.
5. **No `ez-mac-runner` launchd job exists** — confirms via `launchctl list | grep ez` before any VACATE-style directive. (bead `feedback_2026-07-12_no_ez_mac_runner_launchd_job`)
6. **`backup/Mac/` was a stale host profile** — removed in v0.2.1 commit.
7. **Inferring `git worktree remove` solely from `git worktree list` absence** — always inspect `.git/worktrees/<name>/` admin records. Admin directory presence proves deletion was manual `rm -rf`, not clean `git worktree remove`. (bead `disk_magician-shb` / `feedback_2026-07-27_git_worktree_missing_recheck_admin_dir`)
8. **Incomplete `/history` sweeps** — skipping Antigravity (`~/.gemini`), Cursor (`~/.cursor`), or Hermes (`~/.hermes`) yields false negatives. Always run full multi-agent search and pair with snapshot inventory diffs. (bead `disk_magician-ols` / `feedback_2026-07-27_history_must_cover_agy_cursor`)
9. **Misattributing mem0/Qdrant connection failures to API keys** — embedder is local (FastEmbed+Ollama); connection failure indicates a launchd/launcher or cwd/path issue. Follow the 4-step recipe. (bead `disk_magician-8f4` / `feedback_2026-07-27_mem0_qdrant_diagnosis_recipe`)
10. **Proxying worktree recency via `stat <wt>/.git` or `stat <wt>`** — both measure creation age and over-state staleness. Use `scripts/lib/worktree_recency.sh` which fails closed to age 0 (protected). (bead `disk_magician-hhh` / `feedback_2026-07-27_worktree_recency_proxies_wrong`)

## Anti-patterns to flag in code review

- Re-implementing du/dedup in shell when `disk_snapshot.sh` already dedups with a realpath containment trie (schema v2). Live measure if a one-off is needed.
- Source-level `grep` for keys with substrings (e.g. `assert 'measured' not in json.dumps(td)` false-fail when the wanted key is `measured_total_kb`). Test contract: assert on dict keys, not substring matching.
- Heredoc stdin race: `python3 - <<'PY' … | something` — the heredoc wins the fd, so the pipe isn't read. Write to a temp file and pass it as argv.
- Symlink dedup at parent (`/var → /private/var`) for paths given to `du`. Add `-P` always.

## What this skill is NOT

- Not a cleaner (use `disk_magician` for cleanup; this skill explains why something grew).
- Not a real-time monitor (left to `disk-usage-alert.sh` + `pressure_sweep.sh`).
- Not authorized to push commits or merge PRs (read-only forensics + typed recommendations only).

## Exit criteria for the skill

A complete root-cause answer for this machine has:
- [ ] Default `disk-magician audit` three-lane report completed or its named limits were reported
- [ ] Every real directory at or above 100 MiB is recursively itemised, or named on the unfinished frontier with coverage marked incomplete
- [ ] Measured directory leaves are strictly under 100 MiB; every file is its own leaf regardless of size
- [ ] Symlinks are measured as link leaves and never followed
- [ ] Displayed Data equation reconciles measured leaves + measured tail + purgeable estimate + residual = Data used from one accepted leaf ledger
- [ ] Data-used before/after bracket is shown; any drift is marked non-atomic with a residual interval
- [ ] Residual is explicitly not called backup or reclaimable without evidence
- [ ] Phase 0 ground-truth probe done
- [ ] Phase 1 floor deltas computed (last week + last month + all-time min)
- [ ] Phase 2 attribution buckets with credible per-bucket numbers
- [ ] Phase 3 readout in the format above, with explicit limits listed
- [ ] No destructive command proposed without an explicit human-OK gate
- [ ] Honest attribution: where any bucket delta is sourced from a concurrent agent or external sweep, say so
