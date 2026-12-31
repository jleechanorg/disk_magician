#!/usr/bin/env python3
import importlib.util
import unittest
import plistlib
import re
from pathlib import Path


REPO = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "render_template", REPO / "scripts" / "render_template.py"
)
render_template = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(render_template)


class LaunchdPriorityTests(unittest.TestCase):
    def test_all_disk_magician_launchd_templates_are_low_priority(self):
        paths = sorted((REPO / "launchd").glob("*.plist.template"))
        self.assertTrue(paths)
        for path in paths:
            with self.subTest(template=path.name):
                raw = re.sub(r"@[A-Z_]+_SECONDS@", "3600", path.read_text())
                rendered = render_template.configure_launchd_job(raw)
                job = plistlib.loads(rendered.encode())
                self.assertEqual(job["ProcessType"], "Background")
                self.assertEqual(job["Nice"], 15)
                self.assertTrue(job["LowPriorityIO"])
                self.assertEqual(job["EnvironmentVariables"]["DISKM_BACKGROUND"], "1")
                self.assertEqual(job["ProgramArguments"], plistlib.loads(raw.encode())["ProgramArguments"])

    def test_configuration_is_idempotent(self):
        original = '<plist version="1.0"><dict><key>Label</key><string>com.jleechanorg.disk-magician-legacy</string></dict></plist>'
        rendered = render_template.configure_launchd_job(original)
        self.assertEqual(render_template.configure_launchd_job(rendered), rendered)

    def test_existing_priority_is_normalized(self):
        original = '''<plist version="1.0"><dict>
<key>Label</key><string>com.jleechanorg.disk-magician-legacy</string>
<key>Nice</key><integer>7</integer>
</dict></plist>'''
        rendered = render_template.configure_launchd_job(original)
        self.assertEqual(plistlib.loads(rendered.encode())["Nice"], 15)
        self.assertIn("<key>ProcessType</key>", rendered)
        self.assertIn("<key>LowPriorityIO</key>", rendered)

    def test_non_disk_magician_and_systemd_content_is_unchanged(self):
        systemd = "[Service]\nNice=0\n"
        other = '<plist version="1.0"><dict><key>Label</key><string>unrelated</string></dict></plist>'
        self.assertEqual(render_template.configure_launchd_job(systemd), systemd)
        self.assertEqual(render_template.configure_launchd_job(other), other)


if __name__ == "__main__":
    unittest.main()
