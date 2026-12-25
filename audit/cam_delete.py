#!/usr/bin/env python3
"""Delete Dropbox Camera Uploads files older than 1y that are verified present in GCS Archive.
Runs delete_batch (max 1000 per batch, async jobs) through Aside u0 same-origin API.
State: cam_delete_queue.json (remaining), cam_delete_log.tsv (OK/FAIL per path)."""
import json, os, sys, time
HERE=os.path.dirname(os.path.abspath(__file__)); sys.path.insert(0, HERE)
from dbx import aside_eval

PLAN=json.load(open('/Volumes/diskm-scratch/cam_del_plan.json'))
ALL=['/Camera Uploads/'+n for n in PLAN['names']]
QFILE=os.path.join(HERE,'cam_delete_queue.json')
LFILE=os.path.join(HERE,'cam_delete_log.tsv')
if os.path.exists(QFILE):
    queue=json.load(open(QFILE))
else:
    queue=list(ALL)
CH=500

def start_batch(paths):
    js = """
const PATHS=%s;
const body={entries:PATHS.map(p=>({path:p}))};
const r=await fetch('https://www.dropbox.com/2/files/delete_batch',{method:'POST',headers:H,body:JSON.stringify(body),credentials:'include'});
const t=await r.text(); let j=null; try{j=JSON.parse(t);}catch(e){}
return {status:r.status, job:j&&j.async_job_id||null, tag:j&&j['.tag'], text:t.slice(0,240)};
""" % (json.dumps(paths),)
    return aside_eval(js, 90)

def job_check(job):
    js = """
const JOB='%s';
const r=await fetch('https://www.dropbox.com/2/files/delete_batch/check',{method:'POST',headers:H,body:JSON.stringify({async_job_id:JOB}),credentials:'include'});
const t=await r.text(); let j=null; try{j=JSON.parse(t);}catch(e){}
let out=[];
if (j && j.entries) { for (const e of j.entries) {
  const s=JSON.stringify(e);
  if (e['.tag']==='success') out.push('ok');
  else if (/not_found/.test(s)) out.push('notfound');
  else out.push('other:'+s.slice(0,120));
} }
return {status:r.status, tag:j&&j['.tag'], res:out, text:t.slice(0,200)};
""" % (job,)
    return aside_eval(js, 90)

def main(max_minutes=60):
    global queue
    log=open(LFILE,'a'); t0=time.time(); jobs=[]; done=0; fail=0
    while (queue or jobs) and time.time()-t0 < max_minutes*60:
        while queue and len(jobs) < 2:
            chunk=queue[:CH]; queue=queue[CH:]
            r=start_batch(chunk)
            if r and r.get('job'):
                jobs.append((r['job'], chunk)); print('started job for %d, queue=%d'%(len(chunk),len(queue)), flush=True)
            elif r and r.get('tag') == 'complete':
                for p in chunk: log.write('%s\tOK\n'%p)
                log.flush(); done+=len(chunk)
            else:
                print('start failed:', str(r)[:200], 'requeue', len(chunk), flush=True)
                queue=chunk+queue; time.sleep(5); break
        if jobs:
            time.sleep(8)
            still=[]
            for job,chunk in jobs:
                r=job_check(job)
                tag=r.get('tag') if isinstance(r,dict) else None
                if tag=='complete':
                    res=r.get('res') or []
                    retry=[]
                    for idx,p in enumerate(chunk):
                        rr = res[idx] if idx < len(res) else 'missing'
                        if rr=='ok':
                            log.write('%s\tOK\n'%p); done+=1
                        elif rr=='notfound':
                            log.write('%s\tGONE\n'%p); done+=1
                        else:
                            log.write('%s\tRETRY\t%s\n'%(p,rr)); retry.append(p); fail+=1
                    if retry: queue.extend(retry)
                    log.flush()
                    print('job complete %d paths ok/req=%d retry=%d sample=%s; queue=%d'%(len(chunk),len(chunk)-len(retry),len(retry),res[:1],len(queue)), flush=True)
                elif tag=='in_progress':
                    still.append((job,chunk))
                else:
                    print('job check unknown:', str(r)[:200], 'requeue', len(chunk), flush=True)
                    queue.extend(chunk)
            jobs=still
        json.dump(queue, open(QFILE,'w'))
    log.close(); json.dump(queue, open(QFILE,'w'))
    print('DONE done=%d fail=%d queue_left=%d jobs_left=%d t=%.0fs'%(done,fail,len(queue),len(jobs),time.time()-t0), flush=True)

if __name__=='__main__':
    main(float(sys.argv[1]) if len(sys.argv)>1 else 60)
