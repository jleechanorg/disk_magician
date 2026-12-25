#!/usr/bin/env python3
"""Crawl Dropbox backup tree by walking folders breadth-first via Aside repl.
Each repl call lists a batch of folders (non-recursive, with pagination), returns
entries + next folders via stdout JSON. Bounded per call (~30s)."""
import json, os, subprocess, sys, time, glob, urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))
UID='113923210'
NS_DA='3179445009'

def run_batch(ns, paths, budget_ms=25000):
    code = """
const p = await openTab('https://www.dropbox.com/backup/all');
await sleep(2500);
const NS = %s, PATHS = %s, BUDGET = %d;
const res = await p.evaluate(async ({NS, PATHS, BUDGET}) => {
  const uid='%s'; const ck=document.cookie.split(';').map(c=>c.trim());
  const csrf=decodeURIComponent((ck.find(c=>/js_csrf/.test(c))||'').split('=')[1]||'');
  const H={'Content-Type':'application/json','X-Dropbox-Uid':uid,'X-CSRF-Token':csrf};
  if (NS) H['Dropbox-API-Path-Root']=JSON.stringify({'.tag':'namespace_id','namespace_id':NS});
  const post=async(u,b)=>{for(let a=0;a<3;a++){try{const r=await fetch(u,{method:'POST',headers:H,body:JSON.stringify(b),credentials:'include'});const t=await r.text();try{return JSON.parse(t);}catch(e){if(a===2)return {__err:t.slice(0,100)};}}catch(e){if(a===2)return {__err:String(e)};}await new Promise(r=>setTimeout(r,200));}};
  const t0=Date.now();
  const out=[]; let errs=0;
  for (const path of PATHS) {
    if (Date.now()-t0 > BUDGET) break;
    let resp = await post('https://www.dropbox.com/2/files/list_folder', {path, recursive:false, limit:1000});
    if (!resp || resp.__err || resp.error_summary) { errs++; continue; }
    let pages=0;
    while (true) {
      for (const e of (resp.entries||[])) out.push([e['.tag'], e.path_display||e.name, e.size||0, e.content_hash||'', e.client_modified||'']);
      if (!resp.has_more || pages>50 || Date.now()-t0 > BUDGET) break;
      pages++;
      resp = await post('https://www.dropbox.com/2/files/list_folder/continue', {cursor: resp.cursor});
      if (!resp || resp.__err) { errs++; break; }
    }
  }
  return {entries: out, errs, ms: Date.now()-t0};
}, {NS, PATHS, BUDGET});
console.log('BATCH_RESULT ' + JSON.stringify(res));
""" % (json.dumps(ns or ''), json.dumps(paths), budget_ms, UID)
    r = subprocess.run(['aside','repl','--account','u0',code], capture_output=True, text=True, timeout=budget_ms/1000+40)
    out = r.stdout + '\n' + r.stderr
    line = [l for l in out.splitlines() if l.startswith('BATCH_RESULT ')]
    if not line:
        return None
    return json.loads(line[-1][len('BATCH_RESULT '):])

def crawl(ns, roots, outjsonl, max_minutes=20):
    seen_entries = 0
    frontier = list(roots)
    t0 = time.time()
    fh = open(outjsonl, 'a')
    rounds = 0
    while frontier and time.time()-t0 < max_minutes*60:
        batch = frontier[:40]; frontier = frontier[40:]
        res = run_batch(ns, batch)
        rounds += 1
        if res is None:
            print('BATCH_FAIL', len(batch), 'left', len(frontier), 'rounds', rounds, flush=True)
            # retry once with smaller batch
            for p in batch[:8]:
                r2 = run_batch(ns, [p], 12000)
                if r2:
                    for e in r2['entries']:
                        fh.write(json.dumps(e)+'\n'); seen_entries += 1
                        if e[0]=='folder': frontier.append(e[1])
            fh.flush(); continue
        for e in res['entries']:
            fh.write(json.dumps(e)+'\n'); seen_entries += 1
            if e[0]=='folder': frontier.append(e[1])
        fh.flush()
        if rounds % 3 == 0:
            print('ROUND', rounds, 'entries', seen_entries, 'frontier', len(frontier), 'errs', res.get('errs'), 't=%.0fs' % (time.time()-t0), flush=True)
    fh.close()
    print('CRAWL_END entries=%d frontier_left=%d rounds=%d t=%.0fs' % (seen_entries, len(frontier), rounds, time.time()-t0))
    return frontier

if __name__ == '__main__':
    mode = sys.argv[1]
    if mode == 't3h':
        # top-level folders first (list root non-recursively via batch)
        out = os.path.join(HERE, 't3h_entries.jsonl')
        frontier = crawl('', ['/t3h br41n.dbx-external-drive'], out, float(sys.argv[2]) if len(sys.argv)>2 else 18)
        json.dump(frontier, open(os.path.join(HERE,'t3h_frontier.json'),'w'))
    elif mode == 'da':
        out = os.path.join(HERE, 'da_entries.jsonl')
        frontier = crawl(NS_DA, ['/Da Belly'], out, float(sys.argv[2]) if len(sys.argv)>2 else 10)
        json.dump(frontier, open(os.path.join(HERE,'da_frontier.json'),'w'))
