import io
import json
import re
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import update_site


TEMPLATE = Path(__file__).resolve().parents[1] / "site" / "index.html"


def stable_release():
    names = [
        "TableBricks-1.2.3-macos-arm64.dmg",
        "TableBricks-1.2.3-macos-arm64.zip",
        "tablebricks_1.2.3_amd64.deb",
        "tablebricks_1.2.3_arm64.deb",
        "tablebricks-1.2.3-1.x86_64.rpm",
        "tablebricks-1.2.3-1.aarch64.rpm",
    ]
    return {
        "tag_name": "v1.2.3",
        "draft": False,
        "prerelease": False,
        "assets": [
            {
                "name": name,
                "state": "uploaded",
                "size": 1234,
                "browser_download_url": f"{update_site.DOWNLOADS}/v1.2.3/{name}",
            }
            for name in reversed(names)
        ],
    }


class UpdateSiteTests(unittest.TestCase):
    def test_page_uses_both_labels_and_correct_download_order(self):
        release = stable_release()
        page = update_site.render(TEMPLATE.read_text(), release)
        self.assertIn("v1.2.3 · Free", page)
        self.assertIn("v1.2.3 · MIT License", page)
        self.assertEqual(
            re.findall(r'href="([^"]+/releases/download/[^"]+)"', page),
            [asset["browser_download_url"] for asset in reversed(release["assets"])],
        )

    def test_rejects_unstable_releases(self):
        for changes in ({"draft": True}, {"prerelease": True}, {"tag_name": "v1.2.3-rc.1"}):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                update_site.render(TEMPLATE.read_text(), {**stable_release(), **changes})

    def test_incomplete_release_leaves_published_page_untouched(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "index.html"
            output.write_text("previous page")
            for changes in ({"size": 0}, {"state": "new"}, {"browser_download_url": "wrong"}):
                release = stable_release()
                release["assets"][0].update(changes)
                response = io.BytesIO(json.dumps(release).encode())
                with self.subTest(changes=changes), patch("update_site.urlopen", return_value=response):
                    with self.assertRaises(ValueError):
                        update_site.publish(TEMPLATE, output)
                    self.assertEqual(output.read_text(), "previous page")
