#!/usr/bin/env python3
"""Prepare verified, private, expiring Git temp pack backups for diskm."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tarfile


def run(*args):
    return subprocess.check_output(args, text=True).strip()


def backup(pack, entries, scratch):
    # Similar interrupted transfers share large spans even when SHA-256 differs.
    # A single long-window stream keeps those repeated bytes out of the backup.
    dest = scratch / "packs.tar.zst"
    expected = {}
    with dest.open("xb") as out:
        with subprocess.Popen(["zstd", "-q", "-T1", "-1", "--long=29", "-c"],
                              stdin=subprocess.PIPE, stdout=out) as encoder:
            with encoder.stdin, tarfile.open(fileobj=encoder.stdin, mode="w|") as tar:
                for entry in sorted(entries, key=lambda row: row["bytes"]):
                    source = Path(entry["path"])
                    if source.parent != pack or not re.fullmatch(r"tmp_pack_[A-Za-z0-9]{6}", source.name):
                        raise ValueError("unexpected pack path")
                    fd = os.open(source, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
                    with os.fdopen(fd, "rb") as f:
                        m = os.fstat(fd)
                        if not stat.S_ISREG(m.st_mode) or m.st_nlink != 1 or m.st_size != entry["bytes"]:
                            raise ValueError("pack changed before backup")
                        info = tarfile.TarInfo(source.name)
                        info.size, info.mtime = m.st_size, int(m.st_mtime)
                        tar.addfile(info, f)
                        expected[source.name] = entry["sha256"]
            if encoder.wait():
                raise RuntimeError("backup compression failed")
        out.flush()
        os.fsync(out.fileno())

    verified = {}
    with subprocess.Popen(["zstd", "-qdc", "--long=29", dest], stdout=subprocess.PIPE) as decoder:
        with tarfile.open(fileobj=decoder.stdout, mode="r|", bufsize=1024*1024) as tar:
            for item in tar:
                if not item.isfile() or item.name in verified:
                    raise ValueError("invalid archive member")
                digest = hashlib.sha256()
                with tar.extractfile(item) as f:
                    for block in iter(lambda: f.read(1024 * 1024), b""):
                        digest.update(block)
                verified[item.name] = digest.hexdigest()
        while decoder.stdout.read(1024 * 1024):
            pass
        if decoder.wait() or verified != expected or len(verified) != len(entries):
            raise RuntimeError("backup verification failed")
    manifest = scratch / "backup-manifest.json"
    with manifest.open("x") as out:
        json.dump(verified, out, sort_keys=True)
        out.flush()
        os.fsync(out.fileno())
    return manifest


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser()
    parser.add_argument("--diskm", required=True, type=Path)
    parser.add_argument("--repo", required=True, type=Path)
    parser.add_argument("--clean", action="store_true")
    args = parser.parse_args()
    diskm, repo = args.diskm, args.repo
    if not diskm.is_absolute() or not repo.is_absolute() or repo.resolve(strict=True) != repo:
        parser.error("use absolute executable and physical repository paths")
    pack = repo / ".git/objects/pack"
    if pack.resolve(strict=True) != pack:
        raise ValueError("symlinked pack directory")
    state = Path.home() / ".disk_magician_state/git-pack-maintenance"
    state.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (state / (hashlib.sha256(os.fsencode(pack)).hexdigest() + ".lock")).open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        cmd = [diskm, "git-temp-packs", "--repo", repo]
        entries = json.loads(run(*cmd))["entries"]
        if not entries:
            print(json.dumps({"repo": str(repo), "eligible": 0}))
            return
        root_raw = run(diskm, "volume", "path", "scratch")
        if not root_raw:
            raise RuntimeError("no registered Scratch volume")
        root = Path(root_raw).resolve(strict=True)
        scratch = Path(run(diskm, "scratch-new", repo, "git-pack-backup", "--kind", "evidence"))
        if not scratch.is_relative_to(root / "runs") or scratch.resolve(strict=True) != scratch:
            raise RuntimeError("disallowed Scratch allocation")
        status = "abandoned"
        try:
            os.environ["OUTPUT_ROOT"] = str(scratch)
            lease = json.loads(run(diskm, "scratch-lease", scratch))
            if lease["owner_process_state"] != "live" or lease["lease"]["filepath"] != str(scratch):
                raise RuntimeError("no live Scratch lease")
            if shutil.disk_usage(scratch).free < sum(e["bytes"] for e in entries) + 2**30:
                raise RuntimeError("insufficient backup capacity")
            manifest = backup(pack, entries, scratch)
            print(json.dumps({"verified": len(entries), "manifest": str(manifest)}), flush=True)
            if args.clean:
                result = json.loads(run(*cmd, "--clean", "--backup-manifest", manifest))
                result_entries = result.get("entries")
                if not isinstance(result_entries, list):
                    raise RuntimeError("invalid clean result: missing entries")
                non_removed = []
                recovery = []
                for row in result_entries:
                    if not isinstance(row, dict):
                        raise RuntimeError("invalid clean result: malformed entry")
                    outcome = row.get("outcome")
                    kind = outcome.get("result") if isinstance(outcome, dict) else None
                    if not isinstance(kind, str):
                        raise RuntimeError(f"missing removal outcome for {row.get('path')}")
                    if kind != "removed" or outcome.get("parent_synced") is False:
                        item = {"path": row.get("path"), "outcome": outcome}
                        non_removed.append(item)
                        if kind == "recovery_required":
                            recovery.append(item)
                summary = {
                    "repo": str(repo),
                    "removed_bytes": result["removed_bytes"],
                }
                if non_removed:
                    summary["non_removed"] = non_removed
                print(json.dumps(summary), flush=True)
                if recovery:
                    raise RuntimeError(
                        "recovery required for staged pack(s): "
                        + json.dumps(recovery, sort_keys=True)
                    )
            status = "completed"
        finally:
            run(diskm, "scratch-finish", scratch, status)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.CalledProcessError, KeyError, ValueError) as error:
        print(f"git-pack-maintenance: {error}", file=sys.stderr)
        raise SystemExit(1)
