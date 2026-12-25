#!/usr/bin/env python3
"""Crawl a Dropbox backup drive via Aside u0 same-origin API.

Runs short `aside repl` chunks (<=95s each) with cursor persistence in local
JSONL files under this directory. Prints per-chunk summary.
"""
import json, os, subprocess, sys, time, glob, shutil

HERE = os.path.dirname(os.path.abspath(__file__))

def build_code(ns, path, cursor, outfile, budget_ms=80000):
    # JS writes JSONL entries into the aside repl cwd file "crawl_out.json"
    return """
const p = await openTab('https://www.dropbox.com/backup/all');
await sleep(3000);
const res = await p.evaluate(async ({NS, PATH, CURSOR, BUDGET}) => {
  const uid='113923210'; const ck=document.cookie.split(';').map(c=>c.trim());
  const csrf=decodeURIComponent((ck.find(c=>/js_csrf/.test(c))||'').split('=')[1]||'');
  const H={'Content-Type':'application/json','X-Dropbox-Uid':uid,'X-CSRF-Token':csrf};
  if (NS) H['Dropbox-API-Path-Root']=JSON.stringify({'.tag':'namespace_id','namespace_id':NS});
  const post=async(u,b)=>{for(let a=0;a<4;a++){try{const r=await fetch(u,{method:'POST',headers:H,body:JSON.stringify(b),credentials:'include'});const t=await r.text();try{return JSON.parse(t);}catch(e){if(a===3)return {__err:t.slice(0,120)};}}catch(e){if(a===3)return {__err:String(e)};}await new Promise(r=>setTimeout(r,300));}};
  const t0=Date.now(); const entries=[]; let cursor=CURSOR||null; let pages=0; let hasMore=false; let err=null; let first=true;
  while (Date.now()-t0 < BUDGET) {
    let resp;
    if (first && !cursor) resp = await post('https://www.dropbox.com/2/files/list_folder', {path:PATH, recursive:true, limit:2000});
    else resp = await post('https://www.dropbox.com/2/files/list_folder/continue', {cursor});
    first=false;
    if (!resp || resp.__err || resp.error_summary) { err = resp && (resp.__err || resp.error_summary); break; }
    pages++;
    for (const e of (resp.entries||[])) entries.push([e['.tag'], e.path_display||e.name, e.size||0, e.content_hash||'', e.client_modified||'']);
    hasMore = !!resp.has_more;
    cursor = hasMore ? resp.cursor : null;
    if (!hasMore) break;
  }
  return {entries, cursor, hasMore, pages, err, ms: Date.now()-t0};
}, {NS:%s, PATH:%s, CURSOR:%s, BUDGET:%d});
const out = JSON.stringify(res);
console.log('CRAWL_META ' + JSON.stringify({n: res.entries.length, cursor: res.cursor, hasMore: res.hasMore, pages: res.pages, err: res.err, ms: res.ms}));
console.log('CRAWL_DATA_BEGIN' + out + 'CRAWL_DATA_END');
""" % (json.dumps(ns), json.dumps(path), json.dumps(cursor), budget_ms)

def run(ns, path, cursor, outjsonl, budget_ms=80000):
    code = build_code(ns, path, cursor, outjsonl, budget_ms)
    t0 = time.time()
    r = subprocess.run(['aside','repl','--account','u0',code], capture_output=True, text=True, timeout=budget_ms/1000 + 45)
    out = r.stdout + '\n' + r.stderr
    meta_line = [l for l in out.splitlines() if l.startswith('CRAWL_META ')]
    if not meta_line:
        print('NO_META', out[-700:]); return None
    meta = json.loads(meta_line[-1][len('CRAWL_META '):])
    mi = r.stdout.find('CRAWL_DATA_BEGIN')
    if mi < 0:
        print('NO_DATA', 'meta', meta, out[-300:]); return None
    body = r.stdout[mi+len('CRAWL_DATA_BEGIN'):]
    ei = body.find('CRAWL_DATA_END')
    if ei < 0:
        print('NO_END', 'meta', meta); return None
    data = json.loads(body[:ei])
    with open(outjsonl, 'a') as fh:
        for e in data.get('entries', []):
            fh.write(json.dumps(e) + '\n')
    print('CHUNK n=%d pages=%d hasMore=%s err=%s ms=%s wall=%.0f' % (meta['n'], meta['pages'], meta['hasMore'], meta['err'], meta['ms'], time.time()-t0), flush=True)
    return meta

if __name__ == '__main__':
    drive = sys.argv[1]  # 'da' or 't3h'
    if drive == 'da':
        ns, path = '3179445009', '/Da Belly'
    else:
        ns, path = '', '/t3h br41n.dbx-external-drive'
    out = os.path.join(HERE, drive + '_entries.jsonl')
    curfile = os.path.join(HERE, drive + '_cursor.txt')
    cursor = open(curfile).read().strip() if os.path.exists(curfile) else ''
    cursor = json.loads(cursor) if cursor else None
    rounds = int(sys.argv[2]) if len(sys.argv) > 2 else 999
    full_done = False
    for i in range(rounds):
        meta = run(ns, path, cursor, out)
        if meta is None: sys.exit(2)
        if meta.get('cursor'):
            cursor = meta['cursor']
            open(curfile,'w').write(json.dumps(cursor))
        if not meta['hasMore']:
            print('DONE full crawl complete after round', i+1)
            full_done = True
            break
    print('ROUNDS_END full_done=%s' % full_done)
