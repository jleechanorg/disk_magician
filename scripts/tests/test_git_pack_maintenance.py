#!/usr/bin/env python3
"""Regression tests for git_pack_maintenance.py and render_template.py."""
import json
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile
import textwrap
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
RENDER = REPO_ROOT / "scripts" / "render_template.py"
MAINTENANCE = REPO_ROOT / "scripts" / "git_pack_maintenance.py"


def make_fake_diskm(directory: Path, script_body: str) -> Path:
    path = directory / "diskm"
    path.write_text("#!/usr/bin/env python3\n" + textwrap.dedent(script_body), encoding="utf-8")
    path.chmod(0o755)
    return path


class RenderTemplateXmlTest(unittest.TestCase):
    def test_plist_escapes_xml_special_characters_and_preserves_plain_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            diskm = make_fake_diskm(
                tmp_path,
                """
                import json, sys
                if sys.argv[1:] == ["time-windows"]:
                    print(json.dumps({"CLEANUP_HEALTH_INTERVAL_SECONDS": 3600}))
                    sys.exit(0)
                sys.exit(2)
                """,
            )
            template = REPO_ROOT / "launchd" / "com.jleechanorg.disk-magician-git-packs.plist.template"
            output = tmp_path / "rendered.plist"
            tricky_repo = "/tmp/repo&name<1>\"test'dir"
            helper_root = "/tmp/helper&root"
            subprocess.run(
                [
                    sys.executable,
                    str(RENDER),
                    str(template),
                    str(output),
                    "--diskm",
                    str(diskm),
                    "--set",
                    f"REPO={helper_root}",
                    "--set",
                    f"GIT_REPO={tricky_repo}",
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            raw = output.read_text(encoding="utf-8")
            self.assertIn("&amp;", raw)
            self.assertIn("&lt;1&gt;", raw)
            self.assertIn("&quot;", raw)
            self.assertIn("&apos;", raw)
            loaded = plistlib.loads(raw.encode("utf-8"))
            self.assertEqual(loaded["ProgramArguments"][1], f"{helper_root}/scripts/git_pack_maintenance.py")
            self.assertEqual(loaded["ProgramArguments"][5], tricky_repo)
            self.assertEqual(loaded["StartInterval"], 3600)

    def test_systemd_template_does_not_xml_escape_values(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            diskm = make_fake_diskm(
                tmp_path,
                """
                import json, sys
                if sys.argv[1:] == ["time-windows"]:
                    print(json.dumps({"CLEANUP_HEALTH_INTERVAL_SECONDS": 3600}))
                    sys.exit(0)
                sys.exit(2)
                """,
            )
            template = tmp_path / "unit.service.in"
            template.write_text("[Service]\nExecStart=@STATE_PATH@\n", encoding="utf-8")
            output = tmp_path / "unit.service"
            subprocess.run(
                [
                    sys.executable,
                    str(RENDER),
                    str(template),
                    str(output),
                    "--diskm",
                    str(diskm),
                    "--set",
                    "STATE_PATH=/tmp/a&b",
                ],
                check=True,
                capture_output=True,
                text=True,
            )
            self.assertEqual(output.read_text(encoding="utf-8"), "[Service]\nExecStart=/tmp/a&b\n")


class GitPackMaintenanceTest(unittest.TestCase):
    def _setup_fixture(self, tmp_path: Path):
        home = tmp_path / "home"
        home.mkdir()
        repo = tmp_path / "repo"
        pack_dir = repo / ".git" / "objects" / "pack"
        pack_dir.mkdir(parents=True)
        (repo / ".git" / "HEAD").write_text("ref: refs/heads/main\n", encoding="utf-8")
        scratch_root = tmp_path / "scratch"
        run_dir = scratch_root / "runs" / "2026-12-26" / "repo" / "run1"
        run_dir.mkdir(parents=True)
        pack_file = pack_dir / "tmp_pack_AbC123"
        payload = b"PACK\x00\x00\x00\x02sample-bytes"
        pack_file.write_bytes(payload)
        import hashlib

        digest = hashlib.sha256(payload).hexdigest()
        log_file = tmp_path / "calls.jsonl"
        env = {**os.environ, "HOME": str(home)}
        return home, repo.resolve(), pack_file.resolve(), digest, scratch_root.resolve(), run_dir.resolve(), log_file, env

    def _run_maintenance(self, diskm: Path, repo: Path, env: dict, clean: bool = True):
        args = [sys.executable, str(MAINTENANCE), "--diskm", str(diskm), "--repo", str(repo)]
        if clean:
            args.append("--clean")
        return subprocess.run(args, env=env, capture_output=True, text=True)

    def _fake_diskm_script(self, volume_exit: int, volume_out: str, clean_response, scratch_root: Path, run_dir: Path, pack_file: Path, digest: str, log_file: Path):
        return f"""
            import json, os, sys
            args = sys.argv[1:]
            with open({str(log_file)!r}, "a", encoding="utf-8") as log:
                log.write(json.dumps(args) + "\\n")
            if args[:3] == ["volume", "path", "scratch"]:
                if {volume_out!r}:
                    print({volume_out!r})
                sys.exit({volume_exit})
            if args[0] == "scratch-dir":
                print("UNEXPECTED scratch-dir fallback", file=sys.stderr)
                sys.exit(99)
            if args[0] == "git-temp-packs" and "--clean" not in args:
                print(json.dumps({{"clean": False, "entries": [{{"path": {str(pack_file)!r}, "sha256": {digest!r}, "bytes": {pack_file.stat().st_size}}}], "removed_bytes": 0}}))
                sys.exit(0)
            if args[0] == "scratch-new":
                print({str(run_dir)!r})
                sys.exit(0)
            if args[0] == "scratch-lease":
                print(json.dumps({{"owner_process_state": "live", "lease": {{"filepath": {str(run_dir)!r}}}}}))
                sys.exit(0)
            if args[0] == "git-temp-packs" and "--clean" in args:
                print(json.dumps({clean_response!r}))
                sys.exit(0)
            if args[0] == "scratch-finish":
                sys.exit(0)
            sys.exit(2)
        """

    def test_requires_registered_scratch_volume_without_fallback(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            _, repo, pack_file, digest, scratch_root, run_dir, log_file, env = self._setup_fixture(tmp_path)
            diskm = make_fake_diskm(
                tmp_path,
                self._fake_diskm_script(3, "", {"entries": [], "removed_bytes": 0}, scratch_root, run_dir, pack_file, digest, log_file),
            )
            result = self._run_maintenance(diskm, repo, env)
            self.assertNotEqual(result.returncode, 0)
            calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
            self.assertTrue(any(c[:3] == ["volume", "path", "scratch"] for c in calls))
            self.assertFalse(any(c[0] in ("scratch-dir", "scratch-new") for c in calls))

    def test_recovery_required_fails_and_abandons_backup_lease(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            _, repo, pack_file, digest, scratch_root, run_dir, log_file, env = self._setup_fixture(tmp_path)
            clean_resp = {
                "clean": True,
                "removed_bytes": 0,
                "entries": [
                    {
                        "path": str(pack_file),
                        "outcome": {"result": "recovery_required", "stage_created": True, "reason": "unlink failed"},
                    }
                ],
            }
            diskm = make_fake_diskm(
                tmp_path,
                self._fake_diskm_script(0, str(scratch_root), clean_resp, scratch_root, run_dir, pack_file, digest, log_file),
            )
            result = self._run_maintenance(diskm, repo, env)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("recovery_required", result.stderr)
            self.assertIn(str(pack_file), result.stderr)
            self.assertIn(str(pack_file), result.stdout)
            calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
            finishes = [c for c in calls if c[0] == "scratch-finish"]
            self.assertEqual(finishes, [["scratch-finish", str(run_dir), "abandoned"]])

    def test_non_removal_outcomes_are_surfaced_with_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            _, repo, pack_file, digest, scratch_root, run_dir, log_file, env = self._setup_fixture(tmp_path)
            clean_resp = {
                "clean": True,
                "removed_bytes": 0,
                "entries": [
                    {
                        "path": str(pack_file),
                        "outcome": {"result": "restored_mismatch"},
                    }
                ],
            }
            diskm = make_fake_diskm(
                tmp_path,
                self._fake_diskm_script(0, str(scratch_root), clean_resp, scratch_root, run_dir, pack_file, digest, log_file),
            )
            result = self._run_maintenance(diskm, repo, env)
            self.assertEqual(result.returncode, 0, result.stderr)
            lines = [json.loads(line) for line in result.stdout.splitlines()]
            self.assertEqual(lines[-1]["non_removed"][0]["path"], str(pack_file))
            self.assertEqual(lines[-1]["non_removed"][0]["outcome"], {"result": "restored_mismatch"})

    def test_all_removed_completes_cleanly(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            _, repo, pack_file, digest, scratch_root, run_dir, log_file, env = self._setup_fixture(tmp_path)
            clean_resp = {
                "clean": True,
                "removed_bytes": 4096,
                "entries": [
                    {
                        "path": str(pack_file),
                        "outcome": {"result": "removed", "allocated_bytes": 4096, "parent_synced": True},
                    }
                ],
            }
            diskm = make_fake_diskm(
                tmp_path,
                self._fake_diskm_script(0, str(scratch_root), clean_resp, scratch_root, run_dir, pack_file, digest, log_file),
            )
            result = self._run_maintenance(diskm, repo, env)
            self.assertEqual(result.returncode, 0, result.stderr)
            lines = [json.loads(line) for line in result.stdout.splitlines()]
            self.assertEqual(lines[-1], {"repo": str(repo), "removed_bytes": 4096})
            calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
            finishes = [c for c in calls if c[0] == "scratch-finish"]
            self.assertEqual(finishes, [["scratch-finish", str(run_dir), "completed"]])


if __name__ == "__main__":
    unittest.main()
