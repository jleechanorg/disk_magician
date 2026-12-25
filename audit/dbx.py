#!/usr/bin/env python3
"""Dropbox backup access via Aside u0 same-origin API in `aside repl`.

API calls from page context; each call opens a tab, runs one JS evaluation,
closes the tab. Handles 429 with retry_after backoff in JS.
"""
import json, os, subprocess, time, sys

HERE = os.path.dirname(os.path.abspath(__file__))
UID = '113923210'
NS_DA = '3179445009'

def aside_eval(js_body, timeout=150):
    """js_body: JS async function body using helpers post/listFolder/deletePath.
    Returns array/object from evaluate. Writes via console JSON result."""
    code = """
const p = await openTab('https://www.dropbox.com/backup/all');
await sleep(1500);
const out = await p.evaluate(async () => {
  const uid = '%s';
  const ck = document.cookie.split(';').map(c=>c.trim());
  const csrf = decodeURIComponent((ck.find(c=>/js_csrf/.test(c))||'').split('=')[1]||'');
  const H = {'Content-Type':'application/json','X-Dropbox-Uid':uid,'X-CSRF-Token':csrf};
  if (typeof NS !== 'undefined' && NS) H['Dropbox-API-Path-Root'] = JSON.stringify({'.tag':'namespace_id','namespace_id':NS});
  const rawsleep = (ms) => new Promise(r=>setTimeout(r,ms));
  const post = async (url, body) => {
    for (let a=0; a<6; a++) {
      let r, t;
      try { r = await fetch(url, {method:'POST', headers:H, body:JSON.stringify(body), credentials:'include'}); t = await r.text(); }
      catch(e) { await rawsleep(1000); continue; }
      let j = null; try { j = JSON.parse(t); } catch(e) {}
      if (r.status === 429) {
        let wait = 10;
        if (j && j.error && j.error.retry_after) wait = j.error.retry_after;
        else { try { const m = t.match(/retry_after[^0-9]*([0-9]+)/); if (m) wait = +m[1]; } catch(e){} }
        await rawsleep((wait+1)*1000);
        continue;
      }
      if (!j) return {__err:'badjson', status:r.status, text:t.slice(0,200)};
      j.__status = r.status;
      return j;
    }
    return {__err:'too_many_requests'};
  };
  const listAll = async (path, ns, recursive, budgetMs) => {
    const t0 = Date.now();
    const NSs = ns || null;
    if (NSs) H['Dropbox-API-Path-Root'] = JSON.stringify({'.tag':'namespace_id','namespace_id':NSs});
    let r = await post('https://www.dropbox.com/2/files/list_folder', {path, recursive, limit:2000});
    const entries = []; let cursor = null, more=false, pages=0, err=null;
    while (true) {
      if (!r || r.__err || r.error_summary) { err = r && (r.__err || r.error_summary); break; }
      pages++;
      for (const e of (r.entries||[])) entries.push([e['.tag'], e.path_display||e.name, e.size||0, e.content_hash||'', e.client_modified||'']);
      more = !!r.has_more; cursor = more ? r.cursor : null;
      if (!more || Date.now()-t0 > budgetMs) break;
      r = await post('https://www.dropbox.com/2/files/list_folder/continue', {cursor});
    }
    return {entries, cursor, more, pages, err, ms: Date.now()-t0};
  };
  const del = async (path, ns) => {
    if (ns) H['Dropbox-API-Path-Root'] = JSON.stringify({'.tag':'namespace_id','namespace_id':ns});
    const r = await post('https://www.dropbox.com/2/files/delete_v2', {path});
    if (r && r.metadata) return {ok:true, status:r.__status||200};
    const es = r && (r.error_summary || r.__err || JSON.stringify(r).slice(0,120)) || 'unknown';
    if (/not_found/.test(es)) return {ok:true, gone:true, status:r.__status||409};
    return {ok:false, status:r && r.__status, err:es};
  };
  return await (async () => { %s })();
});
console.log('ASIDE_JSON ' + JSON.stringify(out));
""" % (UID, js_body)
    try:
        r = subprocess.run(['aside', 'repl', '--account', 'u0', code], capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        return None
    out = r.stdout + '\n' + r.stderr
    line = [l for l in out.splitlines() if l.startswith('ASIDE_JSON ')]
    if not line:
        return {'__failline': out[-300:]}
    try:
        return json.loads(line[-1][len('ASIDE_JSON '):])
    except Exception as e:
        return {'__parsefail': str(e), 'raw': line[-1][:300]}
