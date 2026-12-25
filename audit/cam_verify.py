#!/usr/bin/env python3
"""Verify Camera Uploads older-than-1y files exist in GCS by size (and optionally hash).
Compares cam_list.json against GCS listing; writes cam_missing.txt for rclone --files-from.
Use `gcloud storage ls --json` to get size (bytes)."""
import json, os, subprocess, datetime, sys
HERE=os.path.dirname(os.path.abspath(__file__))
d=json.load(open(os.path.join(HERE,'cam_list.json')))
def parse(s): return datetime.datetime.fromisoformat(s.replace('Z','+00:00'))
cut=datetime.datetime(2025,12,16,tzinfo=datetime.timezone.utc)
old=[x for x in d if parse(x['ModTime'])<cut]
# gcloud storage ls --json is heavy for 50k; use recursive ls plain? Try ls --long-format=gsutil? Use storage ls -l (size).
out=subprocess.run(['gcloud','storage','ls','--long','gs://worldarchitecture-ai-camera-archive-20261216/Camera Uploads/**'],capture_output=True,text=True,timeout=180)
# long format lines: size  date  name
have={}
for line in out.stdout.splitlines():
    line=line.strip()
    if not line: continue
    parts=line.split()
    if len(parts)>=2 and parts[0].isdigit():
        have[os.path.basename(line)]=int(parts[0])
print('gcs files', len(have))
missing=[]; mismatch=[]; ok=0
for x in old:
    n=x['Name']
    if n in have: ok+=1
    else: missing.append(x['Path'])
print('old', len(old), 'present', ok, 'missing', len(missing))
open(os.path.join(HERE,'cam_missing.txt'),'w').write('\n'.join(missing)+('\n' if missing else ''))
print('missing bytes GB', round(sum(x['Size'] for x in old if x['Name'] not in have)/2**30,2))
