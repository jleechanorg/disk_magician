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

1. Start with direct [filesystem inspection](../../../skills/disk-root-cause/SKILL.md).
   Run `df -kP` on affected mounts, then bounded per-root walks using native
   tools. Include paths outside managed roots. Rank allocated bytes, show
   apparent size, newest content, old-file subtotal, producer and open use.
   Parent age and old-file totals alone cannot qualify a whole build.
2. In parallel check launchd or systemd and existing receipts, if available.
   Distinguish discovered, eligible, held, unsupported and removed. A zero
   candidate count is not a disk inventory. Only consult the native CLI for
   available history, policy checks and scoped action. Skip it entirely for
   direct-only inspection requests.

3. Set `state` to the host’s backup repository. Read the existing report and
   both history scopes for that filesystem. Treat stale or missing data as a gap.

```bash
diskm reclaim-ledger --read-existing --state-dir "${state:?}"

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
