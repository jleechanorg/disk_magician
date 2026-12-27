---
description: Run a background emergency disk cleanup on Mac and jeff-ubuntu.
---

# /diskm-emergency [percent]

Follow the [emergency cleanup skill](../.claude/skills/diskm-emergency/SKILL.md)
while the main task continues. Ask live cmux agents about paths in use when
authorized. Preserve active or uncertain work. Finish the per-filesystem free
space pass, then attempt a frozen oldest-quarter pass over eligible individual
files per host, as defined in the skill. Separately discover and report outside
root usage read-only; do not remove it under this command.

`/diskm-emergency` defaults to 25% free on each filesystem.
`/diskm-emergency 30` requests 30% free. Report measured results and any
shortfall. The percentage specifies the free-space goal.
