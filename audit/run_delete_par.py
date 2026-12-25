#!/usr/bin/env python3
"""Parallel delete of remaining dup paths via 3 concurrent aside_eval chunks."""
import json, os, sys, time
from concurrent.futures import ThreadPoolExecutor
HERE=os.path.dirname(os.path.abspath(__file__)); sys.path.insert(0,HERE)
from dbx import aside_eval

def batch(chunk):
    js = """
const NS='3179445009';
const PATHS = %s;
const out=[]; const t0=Date.now();
for (const path of PATHS) {
  if (Date.now()-t0 > 18000) { out.push([path,false,'BUDGET']); continue; }
  const r = await del(path, NS);
  out.push([path, r.ok, r.err||'']);
}
return out;
""" % json.dumps(chunk)
    res = aside_eval(js, 110)
    if not isinstance(res, list):
        return [(p, False, 'CALLFAIL:'+str(res)[:100]) for p in chunk]
    return res

def main(todo, logpath, workers=3, budget_min=100):
    t0=time.time(); ok=fail=0
    log=open(logpath,'a')
    pending=[]
    done=set()
    # skip already succeeded in any log
    for f in os.listdir(HERE):
        if f.startswith('da_delete_log') and f.endswith('.tsv'):
            for line in open(os.path.join(HERE,f)):
                parts=line.rstrip('\n').split('\t')
                if len(parts)>=2 and parts[1]=='OK': done.add(parts[0])
    q=[p for p in todo if p not in done]
    print('queue', len(q), 'already_done', len(todo)-len(q), flush=True)
    def work(chunk):
        return batch(chunk)
    CH=25
    while q and time.time()-t0 < budget_min*60:
        chunks=[q[i:i+CH] for i in range(0, min(len(q), CH*workers), CH)]
        q=q[len(chunks)*CH:]
        if not chunks: break
        with ThreadPoolExecutor(len(chunks)) as ex:
            results=list(ex.map(work, chunks))
        for chunk, res in zip(chunks, results):
            for path, good, err in res:
                if good:
                    ok+=1; log.write('%s\tOK\n'%path)
                elif err=='BUDGET' or 'user_not_logged_in' in str(err):
                    q.append(path)
                else:
                    if 'CALLFAIL' in str(err) or 'too_many' in str(err):
                        q.append(path)
                    else:
                        fail+=1; log.write('%s\tFAIL\t%s\n'%(path,err))
        log.flush()
        print('ok=%d fail=%d q=%d t=%.0fs' % (ok, fail, len(q), time.time()-t0), flush=True)
        time.sleep(0.8)
    log.close()
    print('DONE ok=%d fail=%d qleft=%d t=%.0fs' % (ok, fail, len(q), time.time()-t0))
    json.dump(q, open(logpath+'.left.json','w'))

if __name__=='__main__':
    todo=json.load(open(sys.argv[1]))
    main(todo, sys.argv[2], int(sys.argv[3]) if len(sys.argv)>3 else 3, float(sys.argv[4]) if len(sys.argv)>4 else 100)
