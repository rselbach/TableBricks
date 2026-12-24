from __future__ import annotations

import io
import json
import re
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from urllib.error import HTTPError

import update_site


TEMPLATE = Path(__file__).resolve().parents[1] / "site" / "index.html.tmpl"


class FakeResponse(io.BytesIO):
    def __init__(self, data: bytes, etag: str | None = None) -> None:
        super().__init__(data)
        self.headers = {"ETag": etag} if etag is not None else {}


def stable_release(tag: str = "v1.2.3"):
    version = tag[1:]
    names = [
        f"TableBricks-{version}-macos-arm64.dmg",
        f"TableBricks-{version}-macos-arm64.zip",
        f"tablebricks_{version}_amd64.deb",
        f"tablebricks_{version}_arm64.deb",
        f"tablebricks-{version}-1.x86_64.rpm",
        f"tablebricks-{version}-1.aarch64.rpm",
    ]
    return {
        "tag_name": tag,
        "draft": False,
        "prerelease": False,
        "assets": [
            {
                "name": name,
                "state": "uploaded",
                "size": 1234,
                "browser_download_url": f"{update_site.DOWNLOADS}/{tag}/{name}",
            }
            for name in reversed(names)
        ],
    }


class UpdateSiteTests(unittest.TestCase):
    def test_page_uses_both_labels_and_correct_download_order(self):
        release = stable_release()
        page = update_site.render(TEMPLATE.read_text(encoding="utf-8"), release)
        self.assertIn("v1.2.3 · Free", page)
        self.assertIn("v1.2.3 · MIT License", page)
        self.assertEqual(
            re.findall(r'href="([^"]+/releases/download/[^"]+)"', page),
            [asset["browser_download_url"] for asset in reversed(release["assets"])],
        )

    def test_rejects_unstable_releases(self):
        template = TEMPLATE.read_text(encoding="utf-8")
        for changes in ({"draft": True}, {"prerelease": True}, {"tag_name": "v1.2.3-rc.1"}):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                update_site.render(template, {**stable_release(), **changes})

    def test_validates_template_placeholders(self):
        release = stable_release()
        template = TEMPLATE.read_text(encoding="utf-8")
        with self.assertRaises(ValueError):
            update_site.render(template.replace("$macos_zip", ""), release)
        with self.assertRaises(ValueError):
            update_site.render(template + "\n$unexpected", release)
        with self.assertRaises(ValueError):
            update_site.render(template + "\n$ ", release)
        escaped = update_site.render(template + "\n<span>$$0</span>", release)
        self.assertIn("<span>$0</span>", escaped)

    def test_incomplete_release_leaves_published_page_and_etag_untouched(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "index.html"
            etag_path = Path(directory) / "etag.json"
            output.write_text("previous page", encoding="utf-8")
            for changes in ({"size": 0}, {"size": True}, {"state": "new"}, {"browser_download_url": "wrong"}):
                release = stable_release()
                release["assets"][0].update(changes)
                response = FakeResponse(json.dumps(release).encode("utf-8"), etag='"bad"')
                with self.subTest(changes=changes), patch("update_site.urlopen", return_value=response):
                    with self.assertRaises(ValueError):
                        update_site.publish(TEMPLATE, output, etag_path=etag_path)
                    self.assertEqual(output.read_text(encoding="utf-8"), "previous page")
                    self.assertFalse(etag_path.exists())

    def test_headers_etag_304_and_invalidation(self):
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            template_path = tmp / "index.html.tmpl"
            output = tmp / "index.html"
            etag_path = tmp / "etag.json"
            template_path.write_text(TEMPLATE.read_text(encoding="utf-8"), encoding="utf-8")

            seen = []

            def fake_open_200(request, timeout=20):
                seen.append(dict(request.header_items()))
                return FakeResponse(json.dumps(stable_release("v1.2.3")).encode("utf-8"), etag='"etag-1"')

            with patch("update_site.urlopen", side_effect=fake_open_200):
                update_site.publish(template_path, output, etag_path=etag_path)

            self.assertEqual(seen[-1]["Accept"], "application/vnd.github+json")
            self.assertIn("TableBricks-Site-Updater", seen[-1]["User-agent"])
            self.assertNotIn("If-none-match", seen[-1])
            self.assertTrue(etag_path.is_file())
            rendered_v123 = output.read_text(encoding="utf-8")

            def fake_open_304(request, timeout=20):
                seen.append(dict(request.header_items()))
                raise HTTPError(request.full_url, 304, "Not Modified", {}, io.BytesIO(b""))

            with patch("update_site.urlopen", side_effect=fake_open_304):
                update_site.publish(template_path, output, etag_path=etag_path)

            self.assertEqual(seen[-1]["If-none-match"], '"etag-1"')
            self.assertEqual(output.read_text(encoding="utf-8"), rendered_v123)

            # Template change invalidates cached ETag so output is re-rendered.
            template_path.write_text(
                template_path.read_text(encoding="utf-8") + "\n<!-- greendale -->\n",
                encoding="utf-8",
            )
            with patch("update_site.urlopen", side_effect=fake_open_200):
                update_site.publish(template_path, output, etag_path=etag_path)
            self.assertNotIn("If-none-match", seen[-1])
            self.assertIn("<!-- greendale -->", output.read_text(encoding="utf-8"))

            # Deleting output also invalidates cached ETag.
            output.unlink()
            with patch("update_site.urlopen", side_effect=fake_open_200):
                update_site.publish(template_path, output, etag_path=etag_path)
            self.assertNotIn("If-none-match", seen[-1])
            self.assertTrue(output.is_file())

    def test_oversized_response_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "index.html"
            output.write_text("previous page", encoding="utf-8")
            payload = json.dumps(stable_release()).encode("utf-8")
            padded = payload + b" " * (update_site.MAX_RESPONSE_BYTES + 1 - len(payload))
            response = FakeResponse(padded, etag='"big"')
            with patch("update_site.urlopen", return_value=response):
                with self.assertRaisesRegex(ValueError, "exceeds"):
                    update_site.publish(TEMPLATE, output)
            self.assertEqual(output.read_text(encoding="utf-8"), "previous page")

    def test_semver_downgrade_rejected_and_same_or_upgrade_allowed(self):
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            template_path = tmp / "index.html.tmpl"
            output = tmp / "index.html"
            etag_path = tmp / "etag.json"
            template_path.write_text(TEMPLATE.read_text(encoding="utf-8"), encoding="utf-8")

            with patch(
                "update_site.urlopen",
                return_value=FakeResponse(json.dumps(stable_release("v1.2.3")).encode("utf-8"), etag='"e1"'),
            ):
                update_site.publish(template_path, output, etag_path=etag_path)
            saved_html = output.read_text(encoding="utf-8")
            saved_etag = etag_path.read_text(encoding="utf-8")

            with patch(
                "update_site.urlopen",
                return_value=FakeResponse(json.dumps(stable_release("v1.2.2")).encode("utf-8"), etag='"e0"'),
            ):
                with self.assertRaises(ValueError):
                    update_site.publish(template_path, output, etag_path=etag_path)
            self.assertEqual(output.read_text(encoding="utf-8"), saved_html)
            self.assertEqual(etag_path.read_text(encoding="utf-8"), saved_etag)

            template_path.write_text(
                template_path.read_text(encoding="utf-8") + "\n<!-- refresh -->\n",
                encoding="utf-8",
            )
            with patch(
                "update_site.urlopen",
                return_value=FakeResponse(json.dumps(stable_release("v1.2.3")).encode("utf-8"), etag='"e2"'),
            ):
                update_site.publish(template_path, output, etag_path=etag_path)
            self.assertIn("<!-- refresh -->", output.read_text(encoding="utf-8"))

            with patch(
                "update_site.urlopen",
                return_value=FakeResponse(json.dumps(stable_release("v1.2.4")).encode("utf-8"), etag='"e3"'),
            ):
                update_site.publish(template_path, output, etag_path=etag_path)
            self.assertIn("v1.2.4 · Free", output.read_text(encoding="utf-8"))
