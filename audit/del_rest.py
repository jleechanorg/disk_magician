#!/usr/bin/env python3
"""Delete remaining exact-duplicate files from da_delete_list after re-verifying
against a fresh full listing. Batches of 300 paths per aside repl; 3 workers."""
import json, os, subprocess, sys, time
from concurrent.futures import ThreadPoolExecutor
HERE=os.path.dirname(os.path.abspath(__file__))
UID='113923210'; NS='3179445009'

# fresh full listing: continue da_after.json with new repl calls until has_more false
def full_list():
    # use one repl session per call; loop
    entries=[]
    resp=None
    code_tpl="""
const p = await openTab('https://www.dropbox.com/backup/all');
await sleep(2000);
const res = await p.evaluate(async ({CURSOR}) => {
  const uid='%s'; const ck=document.cookie.split(';').map(c=>c.trim());
  const csrf=decodeURIComponent((ck.find(c=>/js_csrf/.test(c))||'').split('=')[1]||'');
  const H={'Content-Type':'application/json','X-Dropbox-Uid':uid,'X-CSRF-Token':csrf,
           'Dropbox-API-Path-Root':JSON.stringify({'.tag':'namespace_id','namespace_id':'%s'})};
  const post=async(u,b)=>{const r=await fetch(u,{method:'POST',headers:H,body:JSON.stringify(b),credentials:'include'}); const t=await r.text(); try{return JSON.parse(t);}catch(e){return {__err:t.slice(0,100)};}};
  const t0=Date.now(); const out=[]; let cur=CURSOR; let more=false;
  while (Date.now()-t0 < 26000) {
    let r;
    if (!cur) r = await post('https://www.dropbox.com/2/files/list_folder', {path:'/Da Belly', recursive:true, limit:2000});
    else r = await post('https://www.dropbox.com/2/files/list_folder/continue', {cursor: cur});
    if (!r || r.__err || r.error_summary) break;
    for (const e of (r.entries||[])) out.push([e['.tag'], e.path_display||e.name, e.size||0, e.content_hash||'', e.client_modified||'']);
    more = !!r.has_more; cur = more ? r.cursor : null;
    if (!more) break;
  }
  return {entries: out, cursor: cur, more};
}, {CURSOR: CURSOR_ARG});
console.log('RELIST ' + JSON.stringify(res));
""" % (UID, NS)
    # first from da_after? simpler: restart crawl using recursive list cursor stored in file
    cur=None
    if os.path.exists('relist_cursor.json'):
        cur=json.load(open('relist_cursor.json'))
    while True:
        code=code_tpl.replace('CURSOR_ARG', json.dumps(cur))
        r=subprocess.run(['aside','repl','--account','u0',code],capture_output=True,text=True,timeout=120)
        out=r.stdout+'\n'+r.stderr
        line=[l for l in out.splitlines() if l.startswith('RELIST ')]
        if not line:
            print('RELIST_FAIL', out[-400:]); break
        d=json.loads(line[-1][len('RELIST '):])
        entries.extend(d['entries'])
        if not d.get('more'): 
            print('LIST DONE total', len(entries)); break
        cur=d['cursor']; json.dump(cur, open('relist_cursor.json','w'))
        print('listed', len(entries), flush=True)
    return entries

if __name__ == '__main__':
    after = full_list()
    json.dump(after, open('da_after_full.json','w'))
    nf={e[1]: e[3] for e in after if e[0]=='file'}
    orig=[json.loads(l) for l in open('da_entries.jsonl')]
    ofiles=[r for r in orig if r[0]=='file']
    # remaining dups to delete: from da_delete_list, if path still exists and its hash matches original and keep path still exists with same hash
    d=json.load(open('da_delete_list.json'))
    todo=[]
    for x in d:
        p=x['path']; k=x['keep']; h=x['h']
        if p in nf and nf[p]==h and nf.get(k)==h:
            todo.append(p)
    print('todo remaining', len(todo), 'of', len(d))
    json.dump(todo, open('da_todo_remaining.json','w'))
