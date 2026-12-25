#!/usr/bin/env python3
"""Background full recursive listing via aside_eval chunks (~22s each)."""
import json, os, sys, time
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from dbx import aside_eval

def step(tag, ns, path, outfile, budget_ms=20000):
    curfile = os.path.join(HERE, f'{tag}_cursor.json')
    cursor = json.load(open(curfile)) if os.path.exists(curfile) else None
    js = """
const CURSOR = %s, PATH = %s;
const t0 = Date.now(); let cur = CURSOR; const out = []; let more=false, err=null, pages=0;
let r = cur ? await post('https://www.dropbox.com/2/files/list_folder/continue', {cursor: cur})
            : await post('https://www.dropbox.com/2/files/list_folder', {path: PATH, recursive: true, limit: 2000});
while (Date.now()-t0 < %d) {
  if (!r || r.__err || r.error_summary) { err = r && (r.__err || r.error_summary); break; }
  pages++;
  for (const e of (r.entries||[])) out.push([e['.tag'], e.path_display||e.name, e.size||0, e.content_hash||'', e.client_modified||'']);
  more = !!r.has_more; cur = more ? r.cursor : null;
  if (!more) break;
  r = await post('https://www.dropbox.com/2/files/list_folder/continue', {cursor: cur});
}
return {entries: out, cursor: cur, more, pages, err, ms: Date.now()-t0};
""" % (json.dumps(cursor), json.dumps(path), budget_ms)
    res = aside_eval(js, timeout=110)
    if not res or '__failline' in res or '__parsefail' in res:
        print('FAIL', str(res)[:200], flush=True); return None
    with open(outfile, 'a') as fh:
        for e in res.get('entries', []):
            fh.write(json.dumps(e) + '\n')
    if res.get('cursor'): json.dump(res['cursor'], open(curfile, 'w'))
    elif not res.get('more'):
        json.dump({'_done': True}, open(curfile + '.done', 'w'))
    print('STEP n=%d pages=%s more=%s err=%s ms=%s' % (len(res.get('entries', [])), res.get('pages'), res.get('more'), res.get('err'), res.get('ms')), flush=True)
    return res

if __name__ == '__main__':
    tag, ns, path, outfile = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]
    rounds = int(sys.argv[5]) if len(sys.argv) > 5 else 60
    t0 = time.time()
    for i in range(rounds):
        if os.path.exists(os.path.join(HERE, f'{tag}_cursor.json.done')):
            print('DONE marker'); break
        r = step(tag, ns, path, outfile)
        if r is None: time.sleep(3); continue
        if r.get('err'): time.sleep(8)
        if not r.get('more'): print('LIST DONE t=%.0fs' % (time.time()-t0)); break
    print('EXIT total_lines', sum(1 for _ in open(outfile)), 't=%.0fs' % (time.time()-t0))
