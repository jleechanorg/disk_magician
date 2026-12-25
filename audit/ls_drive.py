#!/usr/bin/env python3
"""Full recursive listing of a Dropbox drive folder with 429 backoff via dbx.aside_eval.
JS paginates inside one repl call for up to ~20s and persists cursor to a file."""
import json, os, sys, subprocess, time
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from dbx import aside_eval

def main(tag, ns, path, outfile, max_calls=30):
    cursor = None
    curfile = os.path.join(HERE, f'{tag}_cursor.json')
    if os.path.exists(curfile):
        cursor = json.load(open(curfile))
    entries = []
    if os.path.exists(outfile):
        entries = [json.loads(l) for l in open(outfile)]
    else:
        open(outfile, 'w').close()
    calls = 0
    t0 = time.time()
    while calls < max_calls:
        calls += 1
        js = """
const NS = %s, PATH = %s, CURSOR = %s;
const t0 = Date.now();
let cur = CURSOR; let out = []; let more = false; let err = null; let pages = 0;
if (!cur) {
  var r = await post('https://www.dropbox.com/2/files/list_folder', {path: PATH, recursive: true, limit: 2000});
} else {
  var r = await post('https://www.dropbox.com/2/files/list_folder/continue', {cursor: cur});
}
while (Date.now() - t0 < 22000) {
  if (!r || r.__err || r.error_summary) { err = r && (r.__err || r.error_summary); break; }
  pages++;
  for (const e of (r.entries || [])) out.push([e['.tag'], e.path_display || e.name, e.size || 0, e.content_hash || '', e.client_modified || '']);
  more = !!r.has_more; cur = more ? r.cursor : null;
  if (!more) break;
  r = await post('https://www.dropbox.com/2/files/list_folder/continue', {cursor: cur});
}
return {entries: out, cursor: cur, more, pages, err, ms: Date.now() - t0};
""" % (json.dumps(ns), json.dumps(path), json.dumps(cursor))
        res = aside_eval(js, timeout=120)
        if not res or '__failline' in res or '__parsefail' in res:
            print('CALL_FAIL', str(res)[:300]); time.sleep(5); continue
        entries.extend(res.get('entries', []))
        with open(outfile, 'a') as fh:
            for e in res.get('entries', []):
                fh.write(json.dumps(e) + '\n')
        if res.get('err'):
            print('ERR', res['err'], 'retrying in 10s'); time.sleep(10)
        cursor = res.get('cursor')
        if cursor: json.dump(cursor, open(curfile, 'w'))
        print('call %d n=%d pages=%s more=%s ms=%s total=%d' % (calls, len(res.get('entries', [])), res.get('pages'), res.get('more'), res.get('ms'), len(entries)), flush=True)
        if not cursor and not res.get('more'):
            print('DONE total', len(entries), 't=%.0fs' % (time.time()-t0))
            return True
    print('MAX_CALLS', calls, 'entries', len(entries), 'cursor_saved', bool(cursor))
    return False

if __name__ == '__main__':
    tag, ns, path, outfile = sys.argv[1], (sys.argv[2] if sys.argv[2] not in ('', 'none') else None), sys.argv[3], sys.argv[4]
    maxc = int(sys.argv[5]) if len(sys.argv) > 5 else 30
    ok = main(tag, ns, path, os.path.join(HERE, outfile), maxc)
    sys.exit(0 if ok else 3)
