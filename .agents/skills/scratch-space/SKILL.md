---
name: scratch-space
description: Single source of truth for agent scratch, temporary files, disposable builds, and evidence paths across macOS and Linux. Use whenever an agent, skill, or workflow needs a scratch directory, temporary file path, build output folder, or evidence directory instead of hardcoding /tmp or OS-specific mountpoints.
---

# Scratch Space (`/scratch-space`) — Single Source of Truth

## Managed disposable work

Verify the registered Scratch mount before estimating peak allocation.

```sh
scratch=$(diskm volume path scratch) || exit 1
diskm volume verify-mount "$scratch" || exit 1
df -kP "$scratch"
```

Set `purpose` and one positive byte budget for all workers and retries. Pass the
real command as positional arguments. Expand output paths inside the child.

```sh
diskm run --repo "$PWD" --purpose "${purpose:?}" --kind build --budget-bytes "${bytes:?}" -- "$@"
```

Use `DISKM_RECORD_FILE` for protected JSONL and `DISKM_BROWSER_PROFILE_DIR`
for a fresh, isolated headless profile. Both are siblings of `OUTPUT_ROOT`
under the same budget. Write disposable files under `DISKM_BUILD_ROOT`
(Cargo defaults to its `target/`). Build jobs use the same root for both.
Evidence jobs have a separate build lease with the same shared budget. Use
`umask 077` and pass the profile explicitly to Chromium or Playwright.
See `archive/scripts/tests/managed_browser.py` for a working producer. Never split
an existing build to reclaim space or reuse personal profiles.

Use `--kind evidence` for retained proof. Pass `OUTPUT_ROOT` to final evidence
writers only. Stop on refusal. Never double-allocate or fall back to checkout, home
caches, unmounted roots or system temp. Stop helpers, wait for children and
complete handoff before exit. The supervisor finishes its own lease. On a host
without run support only, follow the leased procedure in
`~/.claude/SHARED-operations.md` § Workspace. A failed admission never qualifies.

## Evidence handoff

For aggregate temporary evidence at or above 10,000,000 bytes, stream sanitized
content to `gs://wa-test-evidence/agent-evidence-7d/<repo>/<unique-run>/`.
For automatic private recovery and whole-run release, repeat
`--archive-and-release-sanitized RELATIVE_FILE` for **every** reviewed regular
file in the run. This declares owner clearance after recovery and the inactivity
floor. Unlisted files, links and failed verification retain the run. Never pass
unreviewed media, credentials, logs or conversations. The scheduled cleaner
uses the exact approved inventory and the configured private seven-day prefix.
For publish-only evidence at that size, pass
`--publish-sanitized RELATIVE_FILE`, selecting one sanitized file relative to
`OUTPUT_ROOT`. An absolute path, path outside the run, or missing publication
does not complete handoff. Leave the hold for the [automatic review](../../../docs/operator-playbook.md#reading-hourly-expiry-holds).
Stream frames directly to FFmpeg. Keep credentials, secrets and private
sessions out. Verify privacy independently and confirm a seven-day Delete rule
for the exact prefix with
`gcloud storage buckets describe gs://wa-test-evidence --format='json(lifecycle_config)'`.
Soft deletion and link expiry do not prove lifetime. Never change access or
retention. Verify generation-pinned readback against the reviewed immutable
bytes and checksum. Save the receipt before release. If unavailable, preserve
required evidence and report the gap or use an approved alternative with its
retention limits.

## Placement

Use `diskm scratch-temp-file "$PWD" "$purpose"` for a small standalone file,
`diskm scratch-dir` for ad hoc paths and `diskm worktree-new` for worktrees
under `~/.worktrees/<repo>/<name>`. Leave TMPDIR unchanged. Keep persistent
state, profiles, credentials and scheduled executables outside Scratch.
Publish durable reports to `~/roadmap`.
