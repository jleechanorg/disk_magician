#!/usr/bin/env python3
"""Delete remaining duplicate paths using Dropbox delete_batch (async job, up to
1000 entries/call) via Aside u0 same-origin API."""
import json, os, sys, time
HERE=os.path.dirname(os.path.abspath(__file__)); sys.path.insert(0,HERE)
from dbx import aside_eval

NS='3179445009'
CH=200

def start_batch(paths):
    js = """
const NS='%s'; const PATHS=%s;
H['Dropbox-API-Path-Root']=JSON.stringify({'.tag':'namespace_id','namespace_id':NS});
const body={entries:PATHS.map(p=>({path:p}))};
const r=await fetch('https://www.dropbox.com/2/files/delete_batch',{method:'POST',headers:H,body:JSON.stringify(body),credentials:'include'});
const t=await r.text(); let j=null; try{j=JSON.parse(t);}catch(e){}
return {status:r.status, job:j&&j.async_job_id||null, tag:j&&j['.tag'], text:t.slice(0,300)};
""" % (NS, json.dumps(paths))
    return aside_eval(js, 90)

def job_check(job):
    js = """
const NS='%s'; const JOB='%s';
H['Dropbox-API-Path-Root']=JSON.stringify({'.tag':'namespace_id','namespace_id':NS});
const r=await fetch('https://www.dropbox.com/2/files/delete_batch/check',{method:'POST',headers:H,body:JSON.stringify({async_job_id:JOB}),credentials:'include'});
const t=await r.text(); let j=null; try{j=JSON.parse(t);}catch(e){}
return {status:r.status, tag:j&&j['.tag'], text:t.slice(0,600)};
""" % (NS, job)
    return aside_eval(js, 60)

def main(leftfile, logfile, max_minutes=30):
    todo=json.load(open(leftfile))
    queue=list(todo)
    log=open(logfile,'a')
    t0=time.time()
    jobs=[]  # (job_id, paths)
    ok_batches=0
    while (queue or jobs) and time.time()-t0 < max_minutes*60:
        # start up to 3 concurrent jobs
        while queue and len(jobs) < 3:
            chunk=queue[:CH]; queue=queue[CH:]
            r=start_batch(chunk)
            if r and r.get('job'):
                jobs.append((r['job'], chunk))
                print('started job for %d paths, queue=%d' % (len(chunk), len(queue)), flush=True)
            elif r and r.get('tag') == 'complete':
                # small batch completes synchronously; mark all ok (verify via relist later)
                for p in chunk: log.write('%s\tOK\n' % p)
                log.flush(); ok_batches+=1
                print('sync complete for %d paths' % len(chunk), flush=True)
            else:
                print('start failed:', str(r)[:200], 'requeue', len(chunk), flush=True)
                queue.extend(chunk); time.sleep(5); break
        # poll jobs
        if jobs:
            time.sleep(10)
            still=[]
            for job, chunk in jobs:
                r=job_check(job)
                tag = r.get('tag') if isinstance(r, dict) else None
                if tag == 'complete':
                    for p in chunk: log.write('%s\tOK\n' % p)
                    log.flush(); ok_batches+=1
                    print('job complete for %d paths; queue=%d jobs=%d' % (len(chunk), len(queue), len(jobs)-1), flush=True)
                elif tag == 'in_progress':
                    still.append((job, chunk))
                else:
                    print('job check unknown:', str(r)[:200], 'requeue', len(chunk), flush=True)
                    queue.extend(chunk)
            jobs=still
            log.flush()
    log.close()
    print('DONE ok_batches=%d queue_left=%d jobs_left=%d t=%.0fs' % (ok_batches, len(queue), len(jobs), time.time()-t0))
    json.dump({'queue':queue,'jobs':[j for j,_ in jobs]}, open(leftfile+'.state.json','w'))

if __name__=='__main__':
    main(sys.argv[1], sys.argv[2], float(sys.argv[3]) if len(sys.argv)>3 else 30)
