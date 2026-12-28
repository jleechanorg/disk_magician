---
name: diskm
description: Diagnose disk pressure and reclaim verified disposable outputs on Mac and Linux.
---

# Disk Magician

Use the [two-layer policy](../../../AGENTS.md#two-layers-for-operator-directed-cleanup)
for every decision. Use the [emergency procedure](../../../.claude/skills/diskm-emergency/SKILL.md)
when capacity is low. The [playbook](../../../docs/operator-playbook.md#native-cleaner-boundaries)
distinguishes policy from current native behavior.

## Measure both hosts in parallel

1. Check `df -kP` for each affected mount. Compare `diskm scratch-dir` with the
   registered mount. Mac Data and Scratch can share free space. The Linux
   Scratch image consumes root space. Never add the two figures.
2. Read `diskm time-windows`, `diskm reclaim-ledger --read-existing` and recent
   receipts in `~/.disk_magician_state/receipts`. Check launchd or systemd for
   actual starts and results. An installed timer is not proof of reclamation.
3. Set `state` to the host's backup repository. Read both history scopes.
   Use the available samples for that filesystem only.

```bash
diskm history --state-dir "${state:?}" --days 7 --capacity --json
diskm history --state-dir "${state:?}" --days 7 --json
```

Repeat with 30 days. Capacity history answers how much changed. Comparable
complete directory inventories identify where. When those are absent, use
bounded direct file inspection and report current sizes without claiming a
historical delta. Record allocation, hard-link sharing, recent writers and
coverage gaps. Never equate parent dates with file activity.

## Preview only the relevant units

```bash
diskm scratch-sweep --expired --path "${unit:?}"
diskm scratch-sweep --outputs --path "${file:?}"
diskm worktree-archive --root "${worktree:?}"
```

Each line illustrates a separate preview. Use only the matching one. The
individual output mode does not recognize every loose media file. A refusal
does not authorize a broader directory operation. Record the unsupported case.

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
