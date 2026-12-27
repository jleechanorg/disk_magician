---
description: Run a background emergency disk cleanup on Mac and jeff-ubuntu.
---

# /diskm-emergency [percent]

Follow the [emergency cleanup skill](../.claude/skills/diskm-emergency/SKILL.md)
while the main task continues. Ask live cmux agents about paths in use when
authorized. Preserve active or uncertain work. Clean only the specified temp
and registered Scratch roots, oldest eligible directory first.

`/diskm-emergency` defaults to 25% free on each filesystem.
`/diskm-emergency 30` requests 30% free. Report measured results and any
shortfall. The percentage specifies the free-space goal.
