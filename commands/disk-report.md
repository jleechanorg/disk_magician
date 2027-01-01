---
description: Build a read-only disk breakdown reconciled to measured filesystem usage.
description: Generate a full ≥5GiB-granularity disk breakdown report — every node over 5 GiB expanded to its children until each is ≤5 GiB or genuinely opaque, all rows reconciled to total disk capacity (used+free), built via parallel subagent drill-down. Saves to docs/.
metadata:
  type: command
  runtime: claude
---

# /disk-report

Follow [disk-report](../skills/disk-report/SKILL.md). Treat arguments as scope and targets, never as shell commands.
