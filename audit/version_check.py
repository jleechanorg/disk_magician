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
da=[r for r in orig if r[0]=='file' and r[1] not in ok]
t3=[r for r in (json.loads(l) for l in open('t3h_full.jsonl')) if r[0]=='file' and r[2]>0]
print('DaBelly after files', len(da), 'have mtime', sum(1 for r in da if len(r)>4 and r[4]))

def split(bn):
    i=bn.rfind('.'); return (bn[:i], bn[i:].lower()) if i>0 else (bn,'')
SUF = re.compile(r'(?:[-_ ]?edit[-_ ]?(?:2|3|@|crop)?|[-_ ]?recovered|[-_ ]?copy(?:[-_ ]?\d+)?|[-_ ]?crop|[-_ ]?@|\s*\(\d+\)|[-_ ]?fresh|[-_ ]?(?:2|3))$', re.I)
def base(st):
    b=st
    for _ in range(2):
        nb=SUF.sub('', b)
        if nb==b or not nb: break
        b=nb
    return b.lower()

for tag, files in [('DaBelly', da), ('t3h', t3)]:
    g=defaultdict(list)
    for r in files:
        bn=r[1].rsplit('/',1)[1]; st,ext=split(bn)
        g[(r[1].rsplit('/',1)[0], base(st), ext)].append(r)
    groups=[v for v in g.values() if len(v)>1]
    have=[v for v in groups if all(len(x)>4 and x[4] for x in v)]
    print('==', tag, 'same-folder version groups', len(groups), 'with-mtime', len(have))
    same=0; diff=0; diff_extras=0; same_extras=0; examples=[]
    for v in have:
        latest=max(v, key=lambda x:x[4])
        extras_latest=sum(x[2] for x in v if x is not latest)
        if latest[2]>=max(y[2] for y in v):
            same+=1; same_extras+=extras_latest
        else:
            diff+=1; diff_extras+=extras_latest
            big=max(v,key=lambda y:y[2])
            examples.append((round(extras_latest/2**20), latest[1].split('/')[-1], latest[4][:10], round(latest[2]/2**20), big[1].split('/')[-1], round(big[2]/2**20)))
    tot=(same_extras+diff_extras)/2**30
    print('   latest-mtime==largest:', same, 'groups; latest!=largest:', diff, 'groups')
    print('   extras if you delete all but latest-mtime file: %.2f GB' % tot)
    print('   extras if you keep largest file: %.2f GB' % (sum(sum(x[2] for x in sorted(v,key=lambda y:-y[2])[1:]) for v in have)/2**30))
    for e in sorted(examples, reverse=True)[:8]: print('     latest!=largest (MB extra, latest name/date/MB, largest name/MB):', e)
    uniq=sum(1 for v in have if len({x[4][:10] for x in v})==len(v))
    tied=sum(1 for v in have if len({x[4][:10] for x in v})<len(v))
    print('   all-distinct-date groups:', uniq, '| date-tie groups:', tied)
