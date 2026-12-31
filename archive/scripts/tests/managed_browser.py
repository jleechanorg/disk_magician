"""Exercise both producer paths with a new, isolated headless Chromium profile."""
import json
import os
import sys
from pathlib import Path

from playwright.sync_api import sync_playwright

root = Path(os.environ["OUTPUT_ROOT"])
profile = Path(os.environ["DISKM_BROWSER_PROFILE_DIR"])
record = Path(os.environ["DISKM_RECORD_FILE"])
assert root.is_dir() and profile.parent == record.parent == root.parent
assert not profile.exists() and not record.exists()
os.umask(0o077)
with sync_playwright() as browser:
    context = browser.chromium.launch_persistent_context(
        profile, headless=True, executable_path=sys.argv[1] if len(sys.argv) > 1 else None, args=["--disable-background-networking"]
    )
    try:
        page = context.new_page()
        page.set_content("<title>Disk budget test</title><button>Verify</button>")
        page.get_by_role("button", name="Verify").click()
        assert page.title() == "Disk budget test"
        (root / "page.html").write_text(page.content())
        with record.open("x") as stream:
            print(json.dumps({"title": page.title(), "action": "click"}), file=stream)
    finally:
        context.close()
assert any(profile.iterdir()) and not list(root.rglob("*.jsonl"))
assert json.loads(record.read_text())["action"] == "click"
print("isolated browser, protected record and disposable output verified")
