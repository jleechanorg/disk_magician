---
name: diskm-backup
description: Back up older or uncertain files before cleanup. Verify code on GitHub and evidence in private GCS, then report exactly what can be recovered. Never delete.
argument-hint: "[host and exact path or paths]"
---

# Back up before cleanup

Use the [two rules](../../../AGENTS.md#two-layers-for-operator-directed-cleanup) and
[effective settings](../../../docs/operator-playbook.md#cleanup-age-settings) on the owning host.
Read the host settings. At the floor through the backup limit inclusive (default 4–48 hours),
verify recovery of every nonempty unit before cleanup. Beyond that, only known disposable
material can expire directly. A backup-first request requires verified recovery at any age. Keep younger work intact.
An explicit backup request can preserve work at any age.

1. Resolve the exact physical path and check its contents, newest meaningful change,
   holds, open use and dependencies. Keep nested builds and caches with the worktree.
   Back up the entire qualified unit, including captures. Coordinate overlapping work
   to avoid duplicate transfers. No owner sign-off is required.
2. Inventory what must survive, including ignored or untracked source and evidence.
   Match existing backups against current paths and content hashes first. Use both
   routes for mixed units. Respect read-only instructions, KEEP and protected data.
   Never read dotenv files, publish secrets or send private sessions through this skill.
3. Verify the destination and recheck the source after transfer. If files changed,
   refresh the affected backup and reassess the unit. Resolve failures per unit
   and continue with the others.

## Managed producer handoff

Group pending producer receipts by run ID. A single reservation can contain
multiple commands and different exit codes. Check the host's
`admission-v2/<run-id>` terminal record against the producer records and live
filesystem. Match the registered mount, exact output and build paths, device
and inode pairs, and budget. For evidence jobs the two paths differ.
Verify the producer revision separately. Never infer recovery from an exit
code, a reconciled reservation or a producer's pending record.

If a receipt is missing or an identity changed, investigate the whole unit
from live data. Preserve failed-run evidence too. Back up the verified unit
once. Keep the recovery proof outside it. Multi-file trees remain unsupported
by the independent single-artifact cleaner. Report their locations and holds
to the cleanup owner without repackaging them to bypass that restriction.

## Code on GitHub

Confirm the intended GitHub remote, visibility and outgoing content. Check HEAD,
staged and unstaged changes, local refs, LFS objects, submodules and ignored files.
Use native Git for worktrees and standalone repositories. For a missing commit,
push a reviewed commit to a new unused backup branch without switching branches.

```sh
git -C "${repo:?}" push origin "${commit:?}:refs/heads/${backup_branch:?}"
git -C "$repo" ls-remote --heads origin "refs/heads/$backup_branch"
```

Never force push or change the user's index. Verify every required local ref is recoverable from a remote ref.
For a dirty worktree, compare the staged tree with the snapshot parent and the
working files with the snapshot tip. Verify their ancestry back to the original HEAD.
A file can have different edits in both snapshots. A HEAD push alone misses both. Preserve remaining changes in a reviewed private
snapshot or report the gap. Verify LFS and submodule recovery separately.

## Evidence and other needed files in private GCS

Use the host's approved `scratch_private_media_offload` bucket and prefix.
Follow the [private destination checks](../../../docs/operator-playbook.md#independent-media-and-evidence)
for the approved audience, public access prevention,
uniform access and seven-day expiry from upload. Never substitute a public bucket.
Screen and sanitize the payload. Record any omissions. Stream large archives and
retain the relative paths and SHA-256 of each member. For one reviewed regular file:

```sh
gcloud storage cp --if-generation-match=0 "${file:?}" "${unique_uri:?}"
gcloud storage objects describe "$unique_uri" --format='json(generation,size,crc32c_hash)'
```

On upload failure, do not assume an existing object matches. Read the exact generation
with `gcloud storage cat "${unique_uri}#${generation:?}"`. Check command success,
byte count and SHA-256 against the source. For archives verify the member list and
individual hashes too. Preserve symlink metadata without following external targets.

## Return a recovery receipt

Record host, absolute source, inventory, verified ref and commit or generation-pinned
URI, hashes, counts, bytes and gaps in a new private receipt (0600) outside the unit.
Keep backup receipts separate from automated cleanup inputs and approval files.
Distinguish complete copies from selected files, related code and missing material.
A parent folder is not recovered just because one child was backed up.
Stop after backup. Never delete, empty Trash, release leases or clear holds.
Separately authorized cleanup goes through [diskm](../../../.agents/skills/diskm/SKILL.md).
