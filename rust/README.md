# Disk Magician Rust CLI

The native command surface is intentionally small. For disk attribution, use
read-only `df -kP`, `du`, `find` and `lsof`, then compare existing state files
through Git history and `diskm reclaim-ledger --read-existing`. Manual inventory is not a cleanup qualification.

## Supported operations

- `diskm snapshot` records capacity snapshots; `state-commit` and
  `state-publish` manage existing state history.
- `diskm reclaim-ledger --read-existing` reads the published report only.
- `diskm session-prune`, `rotate-logs`, `worktree-new`, `worktree-slim`,
  `worktree-archive`, `evidence-holds`, and `run` follow their policy docs.
- `diskm scratch-sweep --expired` previews/applies eligible whole units;
  `--outputs --path ABSOLUTE_FILE` is for declared independent files.

Do not use retired scan, status, history, frontier, preview, growth,
cleanup-health, scratch-index/search, manifest/qualify/target-apply, or
large-files commands. There is no compatibility path for them.

For managed work, follow the [Scratch procedure](../.agents/skills/scratch-space/SKILL.md).
For cleanup, follow the [operator policy](../AGENTS.md) and
[playbook](../docs/operator-playbook.md).
