---
name: disk-root-cause
description: Entry point for diagnosing live disk usage and historical growth.
---

# Disk root-cause entrypoint

Read the canonical [disk-root-cause procedure](../../../skills/disk-root-cause/SKILL.md).
Start with live `df`, mount boundaries, directory/file allocation, recent writes
and open holders in parallel. Snapshot ledgers add history after current
capacity is measured. A missing or stale ledger never blocks direct inspection.
Removal still requires per-item cleaner qualification through `diskm`.
