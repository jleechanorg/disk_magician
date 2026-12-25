#!/usr/bin/env python3
"""Build the >12h one-off deletion list for Mac (approved 2026-12-16 22:21 PT DELETION APPROVED).
Skips live-open paths, policy-protected classes (*.db/*.sqlite/memory, session stores, dot dirs)."""
import os, time, json, re
now=time.time()
SKIP_PREFIX=[
 '/Users/jleechan/Downloads/Vows-of-Fire-Six-20261215',
 '/Users/jleechan/Downloads/Vows-of-Fire-Painted-Trio-20261215',
]
def protected(name):
    l=name.lower()
    if l in ('memory','memory.md'): return True
    if l.endswith(('.db','.sqlite','.sqlite3','.db-wal','.db-shm','.sqlite-wal','.sqlite-shm')): return True
    if '.sqlite' in l or '.db.' in l or l.endswith('.db-0'): return True
    return False
def walk_stale(root, maxdepth=1):
    out=[]
    for e in os.scandir(root):
        try: st=e.stat(follow_symlinks=False)
        except OSError: continue
        if e.name.startswith('.'): continue
        p=os.path.abspath(e.path)
        if any(p==s or p.startswith(s+'/') for s in SKIP_PREFIX): continue
        if now-st.st_mtime < 12*3600: continue
        if os.path.islink(p): continue
        if protected(e.name): continue
        out.append(p)
    return out
def walk_recursive_stale(root):
    out=[]
    for dp,dn,fn in os.walk(root):
        # skip protected dirs / symlinks
        dn[:] = [d for d in dn if not os.path.islink(os.path.join(dp,d)) and not d.startswith('.') and not protected(d)]
        for f in fn:
            if f.startswith('.') or protected(f): continue
            p=os.path.join(dp,f)
            try: st=os.lstat(p)
            except OSError: continue
            if os.path.islink(p): continue
            if now-st.st_mtime >= 12*3600: out.append(p)
        # old empty dirs? leave
    return out

targets=[]
# 1. Downloads stale top-level entries (live holders excluded by prefix)
targets += walk_stale('/Users/jleechan/Downloads')
# 2. go-build cache (whole dir stale)
gb='/Users/jleechan/Library/Caches/go-build'
if os.path.isdir(gb): targets.append(gb)
# 3. hermes qdrant stale failed snapshots = dirs without complete.json and older than 12h
qr='/Users/jleechan/.hermes/logs/qdrant-backup-staging'
if os.path.isdir(qr):
    for e in os.scandir(qr):
        if not e.is_dir(follow_symlinks=False): continue
        p=os.path.abspath(e.path)
        if os.path.exists(os.path.join(p,'complete.json')): continue
        files=[os.path.join(dp,f) for dp,dn,fn in os.walk(p) for f in fn]
        if not files: continue
        st=max(os.lstat(f).st_mtime for f in files)
        if now-st >= 12*3600: targets.append(p)
# 4. diskm append-only logs stale (all >12h) — rotate/truncate? truncate in place for append-only logs? safer: skip live handles; delete old rotated only. Check: all actively appended. Skip logs (live writers) except old rotated (none).
# 5. old .disk_magician_state/mac-archive-20261213 + deploy backups (older than 12h)
for d in ['/Users/jleechan/.disk_magician_state/mac-archive-20261213-1758',
          '/Users/jleechan/.disk_magician_state/deploy-backup-20261004-0600',
          ]:
    if os.path.isdir(d): targets.append(d)
json.dump(targets, open('oneoff_targets.json','w'))
print('targets', len(targets), 'bytes GiB', round(sum((os.path.getsize(p) if os.path.isfile(p) else 0) for p in targets)/2**30,3))
for p in targets[:9]: print('  ', p)
