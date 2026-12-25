#!/usr/bin/env python3
import json, os, subprocess, time, sys
from concurrent.futures import ThreadPoolExecutor
HERE=os.path.dirname(os.path.abspath(__file__))
UID='113923210'; NS='3179445009'
todo=json.load(open('da_todo_remaining.json'))
CH=120
chunks=[todo[i:i+CH] for i in range(0,len(todo),CH)]
log=open('da_delete_log2.tsv','w')
def do(chunk):
    code = """
const p = await openTab('https://www.dropbox.com/backup/all');
await sleep(1500);
const NS='%s', PATHS=%s;
const res = await p.evaluate(async ({NS, PATHS}) => {
  const uid='%s'; const ck=document.cookie.split(';').map(c=>c.trim());
  const csrf=decodeURIComponent((ck.find(c=>/js_csrf/.test(c))||'').split('=')[1]||'');
  const H={'Content-Type':'application/json','X-Dropbox-Uid':uid,'X-CSRF-Token':csrf,
           'Dropbox-API-Path-Root':JSON.stringify({'.tag':'namespace_id','namespace_id':NS})};
  const out=[];
  for (const path of PATHS) {
    let st=0, err='';
    try {
      const r=await fetch('https://www.dropbox.com/2/files/delete_v2',{method:'POST',headers:H,body:JSON.stringify({path}),credentials:'include'});
      st=r.status; const t=await r.text();
      if (st===200) { out.push([path,true,'']); continue; }
      err=t.slice(0,120);
    } catch(e) { err=String(e); }
    out.push([path, st===409 && /not_found/.test(err), err]);
  }
  return out;
}, {NS, PATHS});
console.log('DELRES ' + JSON.stringify(res));
""" % (NS, json.dumps(chunk), UID)
    try:
        r=subprocess.run(['aside','repl','--account','u0',code],capture_output=True,text=True,timeout=150)
    except subprocess.TimeoutExpired:
        return [(p,False,'TIMEOUT') for p in chunk]
    out=r.stdout+'\n'+r.stderr
    line=[l for l in out.splitlines() if l.startswith('DELRES ')]
    if not line: return [(p,False,'NORES:'+out[-80:].replace('\n',' ')) for p in chunk]
    return json.loads(line[-1][len('DELRES '):])

ok=fail=0; t0=time.time()
with ThreadPoolExecutor(3) as ex:
    for i,res in enumerate(ex.map(do, chunks)):
        for p,s,e in res:
            if s: ok+=1
            else: fail+=1; log.write('%s\tFAIL\t%s\n'%(p,e))
        log.flush()
        if (i+1)%10==0: print('chunks %d/%d ok=%d fail=%d t=%.0fs'%(i+1,len(chunks),ok,fail,time.time()-t0),flush=True)
log.close()
print('DONE ok=%d fail=%d t=%.0fs'%(ok,fail,time.time()-t0))
