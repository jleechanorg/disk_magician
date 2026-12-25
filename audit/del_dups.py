#!/usr/bin/env python3
"""Delete exact content-hash duplicate files (keep canonical copy) via Dropbox API
inside the signed-in Aside u0 tab. Namespace: Da Belly (3179445009)."""
import json, os, subprocess, sys, time
HERE = os.path.dirname(os.path.abspath(__file__))
UID='113923210'; NS='3179445009'
deletes = json.load(open(os.path.join(HERE,'da_delete_list.json')))
paths = [d['path'] for d in deletes]
log = open(os.path.join(HERE,'da_delete_log.tsv'),'a')
code_tpl = """
const p = await openTab('https://www.dropbox.com/backup/all');
await sleep(2000);
const NS=%s, PATHS=%s;
const res = await p.evaluate(async ({NS, PATHS}) => {
  const uid='%s'; const ck=document.cookie.split(';').map(c=>c.trim());
  const csrf=decodeURIComponent((ck.find(c=>/js_csrf/.test(c))||'').split('=')[1]||'');
  const H={'Content-Type':'application/json','X-Dropbox-Uid':uid,'X-CSRF-Token':csrf,
           'Dropbox-API-Path-Root':JSON.stringify({'.tag':'namespace_id','namespace_id':NS})};
  const out=[];
  for (const path of PATHS) {
    let ok=false, err='';
    for (let a=0;a<3;a++) {
      try {
        const r=await fetch('https://www.dropbox.com/2/files/delete_v2',{method:'POST',headers:H,body:JSON.stringify({path}),credentials:'include'});
        const t=await r.text(); let j=null; try{j=JSON.parse(t);}catch(e){}
        if (r.status===200 && j && j.metadata) { ok=true; break; }
        err=r.status+':'+t.slice(0,120);
        if (r.status===409 && /not_found/.test(t)) { ok=true; err='ALREADY_GONE'; break; }
      } catch(e) { err=String(e); }
      await new Promise(r=>setTimeout(r,300));
    }
    out.push([path, ok, err]);
  }
  return out;
}, {NS, PATHS});
console.log('DELRES ' + JSON.stringify(res));
"""
import concurrent.futures
def run_chunk(chunk):
    code = code_tpl % (json.dumps(NS), json.dumps(chunk), UID)
    r = subprocess.run(['aside','repl','--account','u0',code], capture_output=True, text=True, timeout=130)
    out = r.stdout + '\n' + r.stderr
    line = [l for l in out.splitlines() if l.startswith('DELRES ')]
    if not line:
        return [(p, False, 'NO_RESULT: ' + out[-200:].replace('\n',' ')) for p in chunk]
    return json.loads(line[-1][len('DELRES '):])

CH = 60
chunks = [paths[i:i+CH] for i in range(0, len(paths), CH)]
ok = 0; fail = 0; t0=time.time()
with concurrent.futures.ThreadPoolExecutor(3) as ex:
    for i, res in enumerate(ex.map(run_chunk, chunks)):
        for path, success, err in res:
            if success: ok += 1
            else: fail += 1
            log.write('%s\t%s\t%s\n' % (path, 'OK' if success else 'FAIL', err))
        if (i+1) % 10 == 0:
            log.flush()
            print('chunks %d/%d ok=%d fail=%d t=%.0fs' % (i+1, len(chunks), ok, fail, time.time()-t0), flush=True)
log.flush(); log.close()
print('DONE ok=%d fail=%d t=%.0fs' % (ok, fail, time.time()-t0))
