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
SUF=re.compile(r'(?:[-_ ]?edit[-_ ]?(?:2|3|@|crop)?|[-_ ]?recovered|[-_ ]?copy(?:[-_ ]?\d+)?|[-_ ]?crop|[-_ ]?@|\s*\(\d+\)|[-_ ]?fresh)$', re.I)

def build(files):
    g=defaultdict(list)
    for r in files:
        bn=r[1].rsplit('/',1)[1]; st,ext=split(bn)
        # family key: suffix-stripped stem if suffixed, else stem
        key = SUF.sub('', st).lower() if SUF.search(st) else st.lower()
        g[(r[1].rsplit('/',1)[0], key, ext)].append(r)
    fams=[]
    for v in g.values():
        if len(v)<2: continue
        names=[split(x[1].rsplit('/',1)[1])[0] for x in v]
        bare=[n for n in names if not SUF.search(n)]
        suff=[n for n in names if SUF.search(n)]
        if suff and any(bare):
            # require the stripped suffix name equals the bare stem (case-insens)
            if any(SUF.sub('', s).lower()==b.lower() for s in suff for b in bare):
                fams.append(v)
    return fams

for tag, files in [('DaBelly', da), ('t3h', t3)]:
    fams=build(files)
    uniq_latest=0; ties=0; free=0; total=0; tie_bytes=0
    for v in fams:
        mx=max(x[4] for x in v)
        top=[x for x in v if x[4]==mx]
        total+=sum(x[2] for x in v)
        if len(top)==1:
            uniq_latest+=1; free+=sum(x[2] for x in v if x is not top[0])
        else:
            ties+=1; tie_bytes+=sum(x[2] for x in v)
    print(f'== {tag}: real version families={len(fams)} total {total/2**30:.2f} GB')
    print(f'   unique latest timestamp: {uniq_latest} families | extras removable = {free/2**30:.2f} GB')
    print(f'   latest-timestamp ties: {ties} families ({tie_bytes/2**30:.2f} GB total)')
    for v in sorted(fams,key=lambda v:-sum(x[2] for x in v))[:10]:
        s=sorted(v,key=lambda x:x[4])
        print('   %-28s %s' % (split(s[0][1].rsplit("/",1)[1])[0][:28], ' -> '.join('%s(%dMB,%s)%s' % (x[1].split('/')[-1].split('.')[0][-14:], x[2]/2**20, x[4][5:10], '*LATEST*' if x[4]==max(y[4] for y in v) else '') for x in s)))
