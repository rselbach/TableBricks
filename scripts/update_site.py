"""Render the static download page from the latest stable GitHub release."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
from pathlib import Path
from string import Template
from tempfile import TemporaryDirectory
from urllib.error import HTTPError
from urllib.request import Request, urlopen

LATEST = "https://api.github.com/repos/rselbach/TableBricks/releases/latest"
DOWNLOADS = "https://github.com/rselbach/TableBricks/releases/download"
MAX_RESPONSE_BYTES = 1024 * 1024
REQUEST_HEADERS = {
    "Accept": "application/vnd.github+json",
    "User-Agent": "TableBricks-Site-Updater/1 (+https://tablebricks.app)",
    "X-GitHub-Api-Version": "2022-11-28",
}
SEMVER_RE = re.compile(r"v([0-9]+)\.([0-9]+)\.([0-9]+)")
PUBLISHED_LINK_RE = re.compile(rf"{re.escape(DOWNLOADS)}/(v[0-9]+\.[0-9]+\.[0-9]+)/")


def parse_semver(tag: str) -> tuple[int, int, int]:
    match = SEMVER_RE.fullmatch(tag)
    if match is None:
        raise ValueError(f"Expected a stable semver tag, got {tag!r}")
    return int(match.group(1)), int(match.group(2)), int(match.group(3))


def extract_published_tag(html: str) -> str | None:
    tags = PUBLISHED_LINK_RE.findall(html)
    if not tags:
        return None
    return max(tags, key=parse_semver)


def _validate_template_placeholders(template: str, expected: set[str]) -> Template:
    tmpl = Template(template)
    found: set[str] = set()
    for match in tmpl.pattern.finditer(template):
        if match.group("invalid") is not None:
            raise ValueError(f"Invalid placeholder in template at offset {match.start()}")
        name = match.group("named") or match.group("braced")
        if name is not None:
            found.add(name)
    if found != expected:
        missing = sorted(expected - found)
        extra = sorted(found - expected)
        raise ValueError(f"Template placeholder mismatch (missing={missing}, extra={extra})")
    return tmpl


def _atomic_write(path: Path, data: bytes, mode: int) -> None:
    with TemporaryDirectory(dir=path.parent, prefix=f".{path.name}.") as staging:
        temp = Path(staging) / path.name
        temp.write_bytes(data)
        temp.chmod(mode)
        temp.replace(path)


def _load_etag_state(etag_path: Path | None) -> dict | None:
    if etag_path is None or not etag_path.is_file():
        return None
    try:
        state = json.loads(etag_path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError):
        return None
    return state if isinstance(state, dict) else None


def render(template: str, release: dict) -> str:
    if not isinstance(release, dict):
        raise ValueError("Expected a JSON object for release metadata")
    tag = release.get("tag_name")
    if (
        not isinstance(tag, str)
        or release.get("draft") is not False
        or release.get("prerelease") is not False
        or SEMVER_RE.fullmatch(tag) is None
    ):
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
    assets = release.get("assets")
    if not isinstance(assets, list):
        raise ValueError("Expected a list for release assets")
    uploaded = {
        asset["name"]: asset.get("browser_download_url")
        for asset in assets
        if isinstance(asset, dict)
        and isinstance(asset.get("name"), str)
        and asset.get("state") == "uploaded"
        and isinstance(asset.get("size"), int)
        and not isinstance(asset.get("size"), bool)
        and asset["size"] > 0
    }
    links = {}
    for key, name in packages.items():
        url = f"{DOWNLOADS}/{tag}/{name}"
        if uploaded.get(name) != url:
            raise ValueError(f"Missing or unexpected release asset: {name}")
        links[key] = url

    tmpl = _validate_template_placeholders(template, {"tag", *packages})
    return tmpl.substitute(tag=tag, **links)


def publish(template: Path, output: Path, etag_path: Path | None = None) -> None:
    template_bytes = template.read_bytes()
    template_text = template_bytes.decode("utf-8")
    template_sha = hashlib.sha256(template_bytes).hexdigest()

    existing_bytes = output.read_bytes() if output.is_file() else None
    existing_sha = hashlib.sha256(existing_bytes).hexdigest() if existing_bytes is not None else None
    current_tag = (
        extract_published_tag(existing_bytes.decode("utf-8", errors="replace"))
        if existing_bytes is not None
        else None
    )

    headers = dict(REQUEST_HEADERS)
    sent_etag = False
    etag_state = _load_etag_state(etag_path)
    if (
        etag_state is not None
        and existing_bytes is not None
        and isinstance(etag_state.get("etag"), str)
        and etag_state["etag"].strip()
        and etag_state.get("template_sha256") == template_sha
        and etag_state.get("output_sha256") == existing_sha
    ):
        headers["If-None-Match"] = etag_state["etag"].strip()
        sent_etag = True

    request = Request(LATEST, headers=headers)
    try:
        with urlopen(request, timeout=20) as response:
            raw = response.read(MAX_RESPONSE_BYTES + 1)
            if len(raw) > MAX_RESPONSE_BYTES:
                raise ValueError(f"Release response exceeds {MAX_RESPONSE_BYTES} bytes")
            resp_headers = getattr(response, "headers", None)
            response_etag = resp_headers.get("ETag") if resp_headers is not None else None
    except HTTPError as error:
        code = error.code
        error.close()
        if code == 304 and sent_etag:
            return
        raise

    release = json.loads(raw.decode("utf-8"))
    page = render(template_text, release).encode("utf-8")

    if current_tag is not None and parse_semver(release["tag_name"]) < parse_semver(current_tag):
        raise ValueError(
            f"Refusing to downgrade published site from {current_tag} to {release['tag_name']}"
        )

    # Keep serving the previous page until the complete replacement is ready.
    if existing_bytes != page:
        _atomic_write(output, page, 0o644)
        print(f"Published {release['tag_name']} to {output}")

    if etag_path is not None and isinstance(response_etag, str) and response_etag.strip():
        etag_path.parent.mkdir(parents=True, exist_ok=True)
        state = {
            "etag": response_etag.strip(),
            "template_sha256": template_sha,
            "output_sha256": hashlib.sha256(page).hexdigest(),
        }
        _atomic_write(etag_path, (json.dumps(state, indent=2) + "\n").encode("utf-8"), 0o600)


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Render the static download page from the latest stable GitHub release."
    )
    parser.add_argument(
        "--etag-file",
        type=Path,
        help="Optional path (outside web root) storing conditional request ETag state",
    )
    parser.add_argument("template", type=Path, help="Path to HTML template (site/index.html.tmpl)")
    parser.add_argument("output", type=Path, help="Destination path for rendered index.html")
    args = parser.parse_args()
    publish(args.template, args.output, etag_path=args.etag_file)


if __name__ == "__main__":
    main()
