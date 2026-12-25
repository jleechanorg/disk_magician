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

# version ordinal from suffix in stem
def vnum(st):
    m=re.search(r'(?:_(\d+)|-(\d+)|\((\d+)\))$', st)
    if not m: return 1
    for g in m.groups():
        if g: return int(g)+1
    return 1

for tag, files in [('DaBelly', da), ('t3h', t3)]:
    g=defaultdict(list)
    for r in files:
        bn=r[1].rsplit('/',1)[1]; st,ext=split(bn)
        g[(r[1].rsplit('/',1)[0], base(st), ext)].append(r)
    groups=[v for v in g.values() if len(v)>1]
    # timestamp precision / uniqueness
    allsec=sum(1 for v in groups if len({x[4] for x in v})==len(v))
    ties=sum(1 for v in groups if len({x[4] for x in v})<len(v))
    # how many groups have a unique latest timestamp
    uniq_latest=sum(1 for v in groups if sum(1 for x in v if x[4]==max(y[4] for y in v))==1)
    # suffix ordinal vs timestamp order agreement (for groups with distinct vnum)
    agree=0; disagree=0; nom=0
    examples=[]
    for v in groups:
        nums=[(vnum(split(x[1].rsplit('/',1)[1])[0]), x) for x in v]
        if len({n for n,_ in nums})==len(nums):
            bynum=sorted(nums, key=lambda t:t[0])
            bytime=sorted(v, key=lambda x:x[4])
            if [x[1] for _,x in bynum]==[x[1] for x in bytime]: agree+=1
            else:
                disagree+=1
                if len(examples)<5: examples.append([(split(x[1].rsplit('/',1)[1])[0], x[4][:10], round(x[2]/2**20)) for x in sorted(v,key=lambda y:y[4])])
        else: nom+=1
    # same timestamp ties but differing content still? print max spread seconds for these
    import datetime
    def ts(s): return datetime.datetime.strptime(s,'%Y-%m-%dT%H:%M:%SZ').timestamp()
    spreads=[max(ts(x[4]) for x in v)-min(ts(x[4]) for x in v) for v in groups]
    spreads.sort()
    import statistics
    print('==', tag, 'version groups', len(groups))
    print('   unique timestamps all members:', allsec, '| groups with any identical timestamp:', ties)
    print('   groups with a single unique latest timestamp:', uniq_latest)
    print('   suffix-number order == timestamp order: agree %d, disagree %d, ordinal-not-unique %d' % (agree, disagree, nom))
    print('   time spread within group (seconds): min %.0f median %.0f max %.0f' % (spreads[0], statistics.median(spreads), spreads[-1]))
    for e in examples: print('     disagree:', e)
