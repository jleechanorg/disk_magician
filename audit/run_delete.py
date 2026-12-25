#!/usr/bin/env python3
"""Delete todo list via aside_eval batches with internal 429 retry."""
import json, os, sys, time
HERE=os.path.dirname(os.path.abspath(__file__)); sys.path.insert(0,HERE)
from dbx import aside_eval

def batch(chunk):
    js = """
const NS='3179445009';
const PATHS = %s;
const out=[]; const t0=Date.now();
for (const path of PATHS) {
  if (Date.now()-t0 > 5000) { out.push([path,false,'BUDGET']); continue; }
  const r = await del(path, NS);
  out.push([path, r.ok, r.err||'']);
}
return out;
""" % json.dumps(chunk)
    return aside_eval(js, 120)

def loop(todo, logpath, budget_min=20):
    t0=time.time(); ok=fail=0
    log=open(logpath,'a')
    # queue with index pointer; failed items retried after pause
    q=list(todo)
    rounds=0
    while q and time.time()-t0 < budget_min*60:
        rounds+=1
        chunk=q[:30]; q=q[30:]
        res=batch(chunk)
        if not isinstance(res, list):
            # whole-call failure: re-queue after wait
            print('CALLFAIL', str(res)[:160], 'requeue', len(chunk), flush=True)
            q.extend(chunk); time.sleep(12); continue
        for path, good, err in res:
            if good: ok+=1; log.write('%s\tOK\n'%path)
            else:
                if err=='BUDGET': q.append(path); continue
                fail+=1; log.write('%s\tFAIL\t%s\n'%(path,err))
        log.flush()
        if rounds%5==0:
            print('rounds %d ok=%d fail=%d q=%d t=%.0fs' % (rounds, ok, fail, len(q), time.time()-t0), flush=True)
        time.sleep(0.3)
    log.close()
    print('DONE ok=%d fail=%d qleft=%d t=%.0fs' % (ok, fail, len(q), time.time()-t0))
    json.dump(q, open(logpath + '.left.json','w'))

if __name__ == '__main__':
    todo=json.load(open(sys.argv[1]))
    loop(todo, sys.argv[2], float(sys.argv[3]) if len(sys.argv)>3 else 20)
