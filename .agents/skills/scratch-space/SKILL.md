---
name: scratch-space
description: Single source of truth for agent scratch, temporary files, disposable builds, and evidence paths across macOS and Linux. Use whenever an agent, skill, or workflow needs a scratch directory, temporary file path, build output folder, or evidence directory instead of hardcoding /tmp or OS-specific mountpoints.
---

# Scratch Space (`/scratch-space`) — Single Source of Truth

## Purpose (Ponytail / DRY / ZFC Invariant)

Do **not** hardcode `/tmp/...`, `/private/tmp/...`, `/Volumes/diskm-scratch`, or `/home/jleechan/Scratch` across individual skills, prompts, or agent instruction files.

All temporary, disposable build, test scratch, and evidence paths resolve dynamically through **one canonical interface** backed by `diskm` (`~/.config/disk-magician/config.json`) and exported by default in all shell/agent environments via `$DISKM_SCRATCH` and `$CLAUDE_CODE_TMPDIR`:

0. **Default Environment Variables (Pre-exported in `~/.zshenv`, `~/.bashrc`, `~/.profile`, and `~/.claude/settings.json`)**
   - `DISKM_SCRATCH`: Pre-set to the host's active Scratch volume (`/Volumes/diskm-scratch` on macOS, `/home/jleechan/Scratch` on Linux).
   - `CLAUDE_CODE_TMPDIR`: Pre-set to `${DISKM_SCRATCH}/tmp` so Claude Code task scratchpads (`claude-*`) use the Scratch volume automatically by default.

1. **Repo-Scoped Build, Test & Evidence Directories (Managed Lease + Admission)**
   Allocate one run per lifetime. A fresh status file or a held receipt can keep an entire run, including stale frames and checkouts. Give rebuildable intermediates and delivery evidence separate runs. Keep scheduled executables, configuration and persistent state in stable locations outside Scratch.

   In a producer script that needs both runs, allocate both before writing output.

   For a single build or render command, prefer the per-invocation wrapper. It
   creates a unique leased run, sets `DISKM_OUTPUT_DIR`, changes the command's
   working directory to that run, and records completion or failure when the
   command exits:

   ```bash
   diskm scratch-run "$PWD" render --kind render -- ./render.sh --quality high
   ```

   Render is an alias for the existing build lease kind. Commands that write
   to multiple locations should use `DISKM_OUTPUT_DIR` explicitly for each
   disposable output, or allocate separate runs with `scratch-new`.

   ```bash
   OUT_DIR="$(diskm scratch-new "$PWD" render --kind build)" || exit 1
   if ! EVIDENCE_DIR="$(diskm scratch-new "$PWD" delivery --kind evidence)"; then
     echo "Evidence allocation failed. Unused build run is $OUT_DIR" >&2
     diskm scratch-finish "$OUT_DIR" abandoned || echo "Could not finish $OUT_DIR" >&2
     exit 1
   fi
   # Write intermediates to "$OUT_DIR" and selected proof to "$EVIDENCE_DIR".
   # After the last build writer exits and all required outputs are copied:
   diskm scratch-finish "$OUT_DIR" completed || exit 1
   # After publishing required evidence or verifying its hold:
   diskm scratch-finish "$EVIDENCE_DIR" completed || exit 1
   ```

   - Any process of the same user can finish a run. Finish each independently when its writers are done. Use `abandoned` for unused runs.
   - The expired sweep judges each run whole. Even unfinished evidence can expire after the content floor if the owner has exited and no hold applies. Preserve required material in durable storage with appropriate access controls or verify an active evidence hold before releasing ownership. Never publish private delivery records to a public destination.
   - For an existing mixed run, preserve the whole candidate while it has a hold or recent activity. Confirm a scheduled job runs independently of Scratch before retiring its original dependencies.
   - Pass `--owner-pid <PID>` (a process of the same user) to bind the run to a long-lived producer; the run is then kept while that process lives.
   - `diskm scratch-new --kind build|evidence` places new leased runs at `<Scratch>/runs/YYYYMMDD/<repo>/<purpose>-<owner pid>-<creation time in nanoseconds>/`. The lease records its kind and producer owner. Detached Git worktrees created with `--detach` stay under `~/.worktrees/<repo>/`. The ordinary cleanup floor is `CONTENT_FLOOR_HOURS` in `rust/src/time_windows.rs`. See the [operator playbook](../../../docs/operator-playbook.md#disposable-content-uses-the-default-content-floor) for cleanup policy and scoped overrides.

2. **Ad-Hoc Helper Files, PR Bodies, Frame Dumps, Server Logs & Ephemeral Scripts**
   ```bash
   # Resolve the host's active Scratch root (or create/return a subdirectory inside it)
   SCRATCH_ROOT="$(~/.claude/skills/scratch-space/scripts/scratch-dir.sh)"
   SCRATCH_TMP="$(~/.claude/skills/scratch-space/scripts/scratch-dir.sh tmp)"
   ```
   - Example (`gh` PR/issue body file):
     ```bash
     BODY_FILE="$(~/.claude/skills/scratch-space/scripts/scratch-dir.sh gh)/pr_body_$$.md"
     ```
   - Example (ephemeral `mktemp` directory for video frames, clones, or probes):
     ```bash
     WORK_DIR="$(mktemp -d "$(~/.claude/skills/scratch-space/scripts/scratch-dir.sh tmp)/work.XXXXXX")"
     ```
   - Example (dev/test server logs):
     ```bash
     LOG_DIR="$(~/.claude/skills/scratch-space/scripts/scratch-dir.sh "logs/${REPO_NAME}/${BRANCH_NAME}")"
     ```

## What NOT to Put in Scratch

- **Git worktrees**: Always use `~/.worktrees/<repo>/<name>` via `diskm worktree-new <repo-path> <branch>`. Never put git worktrees in Scratch or `/tmp`.
- **Durable reports & roadmaps**: Keep in `~/roadmap/`.
- **Mutable agent state, credentials & transcripts**: Keep in `$HOME` (`~/.claude`, `~/.codex`, `~/.gemini`, `~/.config`).
- **Global `TMPDIR`**: Never remap global `TMPDIR` or replace `/tmp`.

## Host Provisioning Reference

Operators provision or inspect the quota-bounded Scratch volume via `diskm`:
- Provision (optional, recommended 200 GiB): `diskm setup --scratch [--quota-gb 200]`
- Query active mountpoint: `diskm volume path scratch`
- Check volume status: `diskm volume status scratch`
