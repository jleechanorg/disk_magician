---
name: disk-audit
description: Entry point for a live filesystem inventory and growth attribution.
---

# Disk audit

Follow [disk-root-cause](../disk-root-cause/SKILL.md). The first pass is direct,
read-only filesystem inspection: `df`, mounts, bounded directory and individual
file allocation, timestamps and open holders. Run independent roots in
parallel when resources allow. Add compatible snapshot history afterward.
Report incomplete paths and never infer zero use from failed or stale data.
Use `diskm` for any cleaner qualification or removal.
