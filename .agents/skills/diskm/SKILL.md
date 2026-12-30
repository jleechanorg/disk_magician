---
name: diskm
description: Diagnose disk pressure and reclaim verified disposable outputs on Mac and Linux.
---

# Disk Magician

Use the [two-layer policy](../../../AGENTS.md#two-layers-for-operator-directed-cleanup)
for every decision. Use the [emergency procedure](../../../.claude/skills/diskm-emergency/SKILL.md)
when capacity is low. The [playbook](../../../docs/operator-playbook.md#native-cleaner-boundaries)
distinguishes policy from current native behavior.
Pin policy to fetched `origin/main`; flag a stale checkout and verify the
installed binary and scheduled receipts before claiming implementation behavior.

## Measure both hosts in parallel

Use direct read-only inventory from [disk-root-cause](../../../skills/disk-root-cause/SKILL.md): `df -kP`, bounded `du`/`find`, and `lsof`. Read existing ledger and snapshot files from the host state repository; the supported ledger command is `diskm reclaim-ledger --read-existing`. Do not use retired scan, status, history, frontier, or preview commands. Keep current measurement separate from historical inference and report coverage gaps.

## Preview only the relevant units

```bash
diskm scratch-sweep --expired --path "${unit:?}"
diskm scratch-sweep --outputs --path "${file:?}"
diskm worktree-archive --root "${worktree:?}"
```

Each line illustrates a separate preview. Use only the matching one. The
individual output mode does not recognize every loose media file. A refusal is
not an eligibility verdict: identify the exact hold or unsupported case, check
the full inventory and resolve it through a supported exact-scope path. Never
widen scope or bypass the cleaner. Keep unresolved cases local and report them.

For a linked checkout check Git status including untracked and ignored files,
remote ancestry, submodules, LFS objects and local-only refs. Inspect dependencies,
locks, active paths and holds. Preserve dirty or unverified trees even when a
preview marks them as candidates. The archive code may attempt a WIP snapshot.
Never assume it will reject every local edit.

To investigate duplicated assets separately, preview
`diskm worktree-slim --root "${worktree:?}" --exclude "${relative_path:?}"`.
Sparse checkout can break an active consumer. Verify what each consumer needs
before authorizing a change. Neither that preview nor a size target authorizes
removal.

## Verify recovery

Use the emergency procedure's exact-path and identity checks. Compare the
terminal receipt with the deletion log, path absence and net change in
`df -kP`. Report concurrent writes, held bytes, remaining target and the
largest producer. A partial result is not a complete inventory. Do not restart
completed work, remove holds or install a second timer.
