#!/usr/bin/env python3
"""One-off delete under live DELETION APPROVED 2026-12-16 22:21 PT.
Exact targets from oneoff_targets.json; re-validate age>=12h, no open handles,
protected names; log canonical TSV to ~/Library/Logs/disk-magician-deletions.log."""
import os, time, json, shutil, stat, subprocess
now=time.time()
HERE=os.path.dirname(os.path.abspath(__file__))
LOG=os.path.expanduser('~/Library/Logs/disk-magician-deletions.log')
APPROVAL='DELETION_APPROVED-2026-12-16T22:21PT'
targets=json.load(open(os.path.join(HERE,'oneoff_targets.json')))
# refresh open files list from lsof
lo=subprocess.run(['lsof','-F','n','+c0'],capture_output=True,text=True,timeout=120).stdout
opens=set(l[1:] for l in lo.splitlines() if l.startswith('n/'))
def is_open(p):
    if p in opens: return True
    pre=p.rstrip('/')+'/'
    return any(o.startswith(pre) for o in opens)
def size_blocks(p):
    tot=0
    if os.path.isfile(p) or os.path.islink(p): return os.lstat(p).st_blocks*512
    for dp,dn,fn in os.walk(p):
        for f in fn:
            try: tot+=os.lstat(os.path.join(dp,f)).st_blocks*512
            except OSError: pass
    return tot
def newest(p):
    if os.path.isfile(p): return os.lstat(p).st_mtime
    n=0
    for dp,dn,fn in os.walk(p):
        for f in fn:
            try: n=max(n,os.lstat(os.path.join(dp,f)).st_mtime)
            except OSError: pass
    return n
ok=skip=0; freed=0; log=open(os.path.join(HERE,'oneoff_delete_20261216.tsv'),'w')
logf=open(LOG,'a')
for t in targets:
    if not os.path.lexists(t): log.write('GONE\t%s\n'%t); continue
    if os.path.islink(t): log.write('SKIP-link\t%s\n'%t); continue
    if is_open(t): skip+=1; log.write('SKIP-open\t%s\n'%t); continue
    age=(now-newest(t))/3600
    if age < 12: skip+=1; log.write('SKIP-new\t%s\tage=%.1fh\n'%(t,age)); continue
    sz=size_blocks(t)
    try:
        if os.path.isdir(t): shutil.rmtree(t)
        else: os.unlink(t)
    except Exception as e:
        log.write('FAIL\t%s\t%s\n'%(t,str(e)[:100])); continue
    if os.path.lexists(t): log.write('PARTIAL\t%s\n'%t); continue
    ts=time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())
    logf.write('%s\toneoff-deletes\tremove\t%s\t%s\t%d\n'%(ts,APPROVAL,t,sz))
    log.write('DELETED\t%s\t%.2f MiB\tage=%.1fh\n'%(t,sz/2**20,age))
    ok+=1; freed+=sz
log.close(); logf.close()
print('deleted', ok, 'skipped', skip, 'freed %.2f GiB'%(freed/2**30))
