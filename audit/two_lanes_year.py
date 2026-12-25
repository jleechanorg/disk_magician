#!/usr/bin/env python3
"""Recompute remaining Camera Uploads >1y files not yet in GCS, split into 2 lanes
by YEAR (lane0: oldest years, lane1: newest years) so lanes process disjoint year ranges
and do not duplicate listing work of the same folder."""
import json, datetime, os, subprocess
HERE=os.path.dirname(os.path.abspath(__file__))
have=set()
out=subprocess.run(['gcloud','storage','ls','gs://worldarchitecture-ai-camera-archive-20261216/Camera Uploads/*'],capture_output=True,text=True,timeout=300).stdout
for p in out.splitlines():
    if p.strip(): have.add(os.path.basename(p.strip()))
d=json.load(open(os.path.join(HERE,'cam_list.json')))
cut=datetime.datetime(2025,12,16,tzinfo=datetime.timezone.utc)
old=[x for x in d if datetime.datetime.fromisoformat(x['ModTime'].replace('Z','+00:00'))<cut]
todo=[x for x in old if x['Name'] not in have]
years=sorted({x['ModTime'][:4] for x in todo})
mid=len(years)//2
# lane0 oldest half of years, lane1 newest half
y0=set(years[:max(1,mid)]); y1=set(years[max(1,mid):])
l0=[x for x in todo if x['ModTime'][:4] in y0]; l1=[x for x in todo if x['ModTime'][:4] in y1]
for i,part in enumerate([l0,l1]):
    open(f'/tmp/cam_lane{i}.txt','w').write('\n'.join(x['Path'] for x in part)+'\n')
    print('lane',i,'years',sorted({x['ModTime'][:4] for x in part}),'n',len(part),'GB',round(sum(x['Size'] for x in part)/2**30,2))
open(os.path.join(HERE,'cam_todo.txt'),'w').write('\n'.join(x['Path'] for x in todo)+'\n')
print('remaining', len(todo))
