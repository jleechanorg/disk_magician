---
name: scratch-space
description: Admit disposable builds, tests and evidence jobs and verify their output locations.
---

# Managed Scratch

Check [command support](../../../README.md#command-support) on the execution
host first. Use this sequence only with a verified independent release that
implements volume and run. If either is missing, defer the job. Never try a
predecessor, a second allocation or a local fallback.

```sh
scratch=$(diskm volume path scratch) || exit 1
diskm volume verify-mount "$scratch" || exit 1
df -kP "$scratch" || exit 1
```

Estimate peak output for all workers and retries together. Set one positive
byte budget. Set the shell positional arguments to the command and its arguments.
Expand output paths inside the child.

```sh
umask 077
diskm run --repo "$PWD" --purpose "${purpose:?}" --kind build --budget-bytes "${bytes:?}" -- "$@"
```

Keep disposable output in the assigned `OUTPUT_ROOT`. For retained proof use
`--kind evidence` and the assigned `DISKM_BUILD_ROOT` for build intermediates.
Use the supplied isolated browser profile and record path when needed.
Keep personal profiles, credentials and persistent state outside Scratch.
Never change TMPDIR, use unleased directories or override a refusal. Budget
monitoring cannot guarantee a hard filesystem quota.

## Evidence handoff

Count all temporary evidence across the run. At 10 MB aggregate, stream
authorized, sanitized evidence to a unique run under the approved seven-day
publication prefix in the host policy. Stream frames to FFmpeg directly.
Verify the exact prefix's lifecycle, generation, size and checksum. Store
the receipt before exit. Never change access or retention to publish.

Keep private recovery separate. Follow [diskm-backup](../../../.claude/skills/diskm-backup/SKILL.md).
If verification fails, protect the originals and report the gap. Wait for all
children and complete handoff before exiting. The supervisor manages the claim.
Preserve ballast and holds. Use [the cleanup checklist](../diskm/SKILL.md)
for any later authorized removal.

Use `diskm scratch-temp-file "$PWD" "$purpose"` only for small standalone files
when supported. For a new worktree use the supported worktree allocator under
`~/.worktrees/<repo>/<name>`. If absent, use an existing authorized checkout
or defer creation. A directory resolver alone grants no admission.
