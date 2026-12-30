---
name: diskm-quick
description: Find move and deletion candidates on Mac and Linux using read-only shell commands, without invoking diskm.
argument-hint: "[absolute path or host and scope]"
disable-model-invocation: true
---

# Quick disk triage

Inspect only. Never invoke `diskm`, move, upload, push, delete, change holds or
finish leases. Use the requested scope. If unspecified, check Mac Data and
`ssh jeff-ubuntu` root, including each Scratch mount, temp, home and worktrees.

## Two rules

1. **Identify the unit first.** A repository, worktree or build is atomic.
   Use the outer unit, even for a nested build, screenshot or ignored
   `.godot` cache. Show cache size separately without counting it twice.
   Only genuinely independent media or evidence qualifies file by file.
2. **Apply age and recovery to that unit.** Keep anything under four hours.
   Use newest meaningful content and build finish time, not chmod, link
   count changes or parent directory age. Use each loose file's own mtime.
   At four hours or older, classify released disposable builds as whole
   deletion candidates after confirmed completion or terminal abandonment.
   Released clean worktrees need verified GitHub recovery of all required
   content. Evidence needs verified private seven-day GCS recovery even
   beyond 48 hours. If proof is missing, list the backup needed first.

## Manual inspection

Run on the owning host. Set `root` to one verified absolute physical directory
and `unit` to an exact candidate. Use one walk at a time. Start with:

```sh
df -kP "$root"
du -kx -d 1 "$root" | sort -nr
find "$root" -xdev -exec python3 -B -c '
import json, os, sys
for p in sys.argv[1:]:
    try:
        s = os.lstat(p)
        print(json.dumps([p, s.st_dev, s.st_ino, s.st_nlink, s.st_blocks*512,
                          s.st_size, s.st_mtime, getattr(s, "st_birthtime", None)]))
    except OSError as e:
        print(repr(e), repr(p), file=sys.stderr)
' {} +
```

Aggregate the JSON rows in memory by unit. Keep errors visible. Use directory
rows for membership and allocation, not as a shortcut for content age.
Include small files in age checks. Don't follow symlinks. Drill down through
directories ≥100 MiB. Count shared inodes once and flag external hard links
or shared extents. Never add Scratch to its backing pool. Don't open secrets.

For each unit check ancestors and descendants for Git and build boundaries.
Use `GIT_OPTIONAL_LOCKS=0 git -C "$unit" status --porcelain --untracked-files=all`
and `git -C "$unit" ls-remote origin` for repositories. Verify the intended
GitHub ref and recovery of ignored source, local refs, LFS and submodules.
For evidence check the exact receipt, private access, seven-day Delete rule,
generation-pinned readback and checksum against the current file.

Check `ps -axo pid,ppid,pgid,comm`, scoped `lsof +D "$unit"` (or
`lsof "$unit"` for a file), owner release, lease, terminal journal and
`~/.disk_magician_state/evidence-holds.json`. An exited shell alone proves
nothing. Keep active children, open files or working directories, unknown
owners, KEEP paths, open reviews, protected data, dirty work and uncertain
units. A prior cleaner refusal is a clue to investigate. Never bypass a hold.

Report exact path, owner, age, allocated/apparent GiB, proof and verdict
(**keep**, **backup first**, **eligible whole**, **eligible file**).
Separate missing checks from confirmed blockers. Show non-overlapping totals,
free space and gap to 200 GiB per host. Name incomplete paths, permission
errors, timeouts and omitted rows. A display limit never limits discovery.
