---
name: disk-report
description: Build a read-only file and directory report reconciled to live filesystem capacity.
---

# Disk report

Use [live attribution](../disk-root-cause/SKILL.md). Keep the report read-only.
Use a separate table per host and include the measurement times.

| Filesystem | Used GiB | Lowest used in 7 days | Change | Lowest available in 7 days | Available now | Shortfall |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Host and mount | | | | | | |

Show sample dates, counts, gaps and the target. Mark missing measurements unknown.
Explain shared or loop-backed mounts before comparing headroom.

For each parent over 5 GiB, show direct files, child allocations and any residual.
Continue down to the [inventory threshold](../../AGENTS.md#do-the-work) in
the supporting data. List each large file, path, allocation, apparent size,
newest meaningful change, likely producer, evidence, hold and next action.
Name every inaccessible or omitted area. If a sample is shown, count deferred rows.

Separate measured growth from likely causes, and old bytes from verified eligible
units. Include a private path-level attachment when requested. Never publish
private paths or commit reports automatically.
