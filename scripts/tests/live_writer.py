"""Measure a real current-user writer outside managed trees. Run from repo root."""
import json
import os
from pathlib import Path
import subprocess
import sys

binary = Path(sys.argv[1]) if len(sys.argv) > 1 else Path.home() / ".local/bin/diskm"
path = Path(subprocess.check_output(
    [binary, "scratch-temp-file", Path.cwd(), "writer-observation"], text=True
).strip())
assert path.resolve() == path and path.stat().st_size == 0


def sample():
    result = json.loads(subprocess.check_output([binary, "writers"]))
    assert not result["incomplete"]
    return [row for row in result["writers"] if row["pid"] == os.getpid()]


with path.open("ab", buffering=0) as stream:
    assert not sample()
    before = path.stat().st_blocks
    stream.write(os.urandom(65536))
    os.fsync(stream.fileno())
    delta = (path.stat().st_blocks - before) * 512
    rows = sample()
    assert delta > 0 and len(rows) == 1 and rows[0]["bytes"] == delta, (delta, rows)
    assert int(rows[0]["device"]) == path.stat().st_dev and rows[0]["name"]
    print("PASS writer", rows[0])
assert not sample()
print("PASS closed handle")
