---
description: Explain current disk pressure and attribute growth from live filesystem evidence.
metadata:
  type: command
  runtime: claude
---

# /disk-root-cause

Follow the [disk-root-cause skill](../skills/disk-root-cause/SKILL.md). Inspect
live filesystem capacity and bounded direct usage first. Add snapshot history
when compatible data exists. Answer with current headroom, largest consumers,
growth attribution and incomplete coverage. Any removal uses `diskm` after
item-specific qualification.

Examples:

```text
/disk-root-cause why is my disk filling up
/disk-root-cause what grew in the last week
/disk-root-cause compare the 7 day floor with now
```
