import json, re, os
from collections import defaultdict

orig=[json.loads(l) for l in open('da_entries.jsonl')]
ok=set()
for f in ['da_delete_log.tsv','da_delete_log2.tsv','da_delete_log3.tsv','da_delete_log4.tsv','da_delete_log5.tsv','da_delete_batch.tsv']:
    if os.path.exists(f):
        for l in open(f):
            p=l.rstrip('\n').split('\t')
            if len(p)>=2 and p[1]=='OK': ok.add(p[0])
ok.add('/Da Belly/Da Belly.dbx-external-drive/Retouching_Clients/Ryder_Dec_2013/101EOS5D/_MG_0316.JPG')
da=[r for r in orig if r[0]=='file' and r[1] not in ok and len(r)>4]
t3=[r for r in (json.loads(l) for l in open('t3h_full.jsonl')) if r[0]=='file' and r[2]>0 and len(r)>4]
def split(bn):
    i=bn.rfind('.'); return (bn[:i], bn[i:].lower()) if i>0 else (bn,'')
EXPL = re.compile(r'(?:[-_ ]?(?:[2-9])|[-_ ]?edit(?:[-_ ]?(?:2|3|@|crop))?|[-_ ]?recovered|[-_ ]?copy(?:[-_ ]?\d+)?|[-_ ]?crop|[-_ ]?@|\s*\(\d+\)|[-_ ]?fresh)$', re.I)
def bare_of(st): return EXPL.sub('', st).lower()
def fams_of(files):
    bydir=defaultdict(list)
    for r in files:
        bn=r[1].rsplit('/',1)[1]; st,ext=split(bn); bydir[(r[1].rsplit('/',1)[0], ext)].append(r)
    out=[]; seen=set()
    for (d,ext), arr in bydir.items():
        names=defaultdict(list)
        for x in arr: names[split(x[1].rsplit('/',1)[1])[0].lower()].append(x)
        for x in arr:
            st=split(x[1].rsplit('/',1)[1])[0]
            if not EXPL.search(st): continue
            b=bare_of(st)
            if b and b!=st.lower() and names.get(b):
                mem=list({id(y):y for y in names[b]+[z for z in arr if bare_of(split(z[1].rsplit('/',1)[1])[0])==b]}.values())
                k=tuple(sorted(y[1] for y in mem))
                if len(mem)>=2 and k not in seen: seen.add(k); out.append(mem)
    return out
manifest={}
for tag, files in [('DaBelly', da), ('t3h', t3)]:
    fams=fams_of(files)
    rows=[]
    for v in fams:
        mx=max(x[4] for x in v)
        latest=[x for x in v if x[4]==mx]
        rows.append({
          'folder': v[0][1].rsplit('/',1)[0],
          'latest_unique': len(latest)==1,
          'latest': [{'path': x[1], 'size': x[2], 'mtime': x[4], 'largest': x[2]==max(y[2] for y in v)} for x in latest],
          'older': [{'path': x[1], 'size': x[2], 'mtime': x[4]} for x in v if x not in latest],
          'older_bytes': sum(x[2] for x in v if x not in latest),
        })
    manifest[tag]=rows
    print(tag, 'families', len(rows), 'unique_latest', sum(r['latest_unique'] for r in rows), 'older_bytes_GB', round(sum(r['older_bytes'] for r in rows)/2**30,2))
json.dump(manifest, open('version_manifest.json','w'))
