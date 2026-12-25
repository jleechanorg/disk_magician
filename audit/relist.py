import json, subprocess, sys, os
HERE=os.path.dirname(os.path.abspath(__file__))
code = """
const p = await openTab('https://www.dropbox.com/backup/all');
await sleep(2000);
const res = await p.evaluate(async () => {
  const uid='113923210'; const ck=document.cookie.split(';').map(c=>c.trim());
  const csrf=decodeURIComponent((ck.find(c=>/js_csrf/.test(c))||'').split('=')[1]||'');
  const H={'Content-Type':'application/json','X-Dropbox-Uid':uid,'X-CSRF-Token':csrf,
           'Dropbox-API-Path-Root':JSON.stringify({'.tag':'namespace_id','namespace_id':'3179445009'})};
  const post=async(u,b)=>{for(let a=0;a<4;a++){try{const r=await fetch(u,{method:'POST',headers:H,body:JSON.stringify(b),credentials:'include'});const t=await r.text();try{return JSON.parse(t);}catch(e){if(a===3)return {__err:t.slice(0,100)};}}catch(e){if(a===3)return {__err:String(e)};}}};
  const t0=Date.now(); const entries=[]; let pages=0;
  let resp = await post('https://www.dropbox.com/2/files/list_folder', {path:'/Da Belly', recursive:true, limit:2000});
  while (Date.now()-t0 < 28000) {
    if (!resp || resp.__err || resp.error_summary) break;
    pages++;
    for (const e of (resp.entries||[])) entries.push([e['.tag'], e.path_display||e.name, e.size||0, e.content_hash||'', e.client_modified||'']);
    if (!resp.has_more) break;
    resp = await post('https://www.dropbox.com/2/files/list_folder/continue', {cursor: resp.cursor});
  }
  return {entries, pages, ms: Date.now()-t0, more: !!(resp && resp.has_more)};
});
console.log('RELIST_BEGIN' + JSON.stringify(res) + 'RELIST_END');
"""
r=subprocess.run(['aside','repl','--account','u0',code],capture_output=True,text=True,timeout=120)
out=r.stdout+'\n'+r.stderr
a=out.find('RELIST_BEGIN'); b=out.find('RELIST_END')
if a<0 or b<0:
    print('FAIL', out[-600:]); sys.exit(2)
d=json.loads(out[a+len('RELIST_BEGIN'):b])
json.dump(d, open(os.path.join(HERE,'da_after.json'),'w'))
print('n',len(d['entries']),'pages',d['pages'],'more',d['more'],'ms',d['ms'])
