"""Render the static download page from the latest stable GitHub release."""

import json
import re
import sys
from pathlib import Path
from string import Template
from tempfile import TemporaryDirectory
from urllib.request import urlopen

LATEST = "https://api.github.com/repos/rselbach/TableBricks/releases/latest"
DOWNLOADS = "https://github.com/rselbach/TableBricks/releases/download"


def render(template: str, release: dict) -> str:
    tag = release["tag_name"]
    if release["draft"] or release["prerelease"] or not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
        raise ValueError(f"Expected a stable release, got {tag!r}")

    version = tag[1:]
    packages = {
        "macos_dmg": f"TableBricks-{version}-macos-arm64.dmg",
        "macos_zip": f"TableBricks-{version}-macos-arm64.zip",
        "deb_amd64": f"tablebricks_{version}_amd64.deb",
        "deb_arm64": f"tablebricks_{version}_arm64.deb",
        "rpm_x86_64": f"tablebricks-{version}-1.x86_64.rpm",
        "rpm_aarch64": f"tablebricks-{version}-1.aarch64.rpm",
    }
    uploaded = {
        asset["name"]: asset["browser_download_url"]
        for asset in release["assets"]
        if asset["state"] == "uploaded" and asset["size"] > 0
    }
    links = {}
    for key, name in packages.items():
        url = f"{DOWNLOADS}/{tag}/{name}"
        if uploaded.get(name) != url:
            raise ValueError(f"Missing or unexpected release asset: {name}")
        links[key] = url
    return Template(template).substitute(tag=tag, **links)


def publish(template: Path, output: Path) -> None:
    with urlopen(LATEST, timeout=20) as response:
        release = json.load(response)
    page = render(template.read_text(encoding="utf-8"), release).encode("utf-8")
    if output.exists() and output.read_bytes() == page:
        return

    # Keep serving the previous page until the complete replacement is ready.
    with TemporaryDirectory(dir=output.parent, prefix=".index.") as staging:
        temp = Path(staging) / output.name
        temp.write_bytes(page)
        temp.chmod(0o644)
        temp.replace(output)
    print(f"Published {release['tag_name']} to {output}")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("usage: update_site.py TEMPLATE OUTPUT")
    publish(Path(sys.argv[1]), Path(sys.argv[2]))
