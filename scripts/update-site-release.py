#!/usr/bin/env python3
"""Refreshes site/release.json from a GitHub Release's actual assets."""
import json
import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
TAG = sys.argv[1] if len(sys.argv) > 1 else "v0.1.4"

raw = subprocess.check_output(
    ["gh", "release", "view", TAG, "--json", "tagName,publishedAt,assets"],
    text=True,
)
data = json.loads(raw)

def fmt_mb(n: int) -> str:
    return f"{n / 1_000_000:.1f} MB"

PLATFORMS = [
    ("windows", "Windows", "x64", "zip", "-windows-x64.zip"),
    ("macos", "macOS", "arm64", "tar.gz", "-macos-arm64.tar.gz"),
    ("linux", "Linux", "x64", "tar.gz", "-linux-x64.tar.gz"),
]

downloads = []
for pid, os_name, arch, fmt, suffix in PLATFORMS:
    for asset in data.get("assets", []):
        if asset["name"].endswith(suffix) and not asset["name"].endswith(".sha256"):
            downloads.append({
                "id": pid,
                "os": os_name,
                "arch": arch,
                "format": fmt,
                "size_bytes": asset["size"],
                "size_label": fmt_mb(asset["size"]),
                "url": asset["url"],
            })
            break

out = {
    "version": data["tagName"],
    "released_at": data["publishedAt"][:10],
    "downloads": downloads,
}
dest = ROOT / "site" / "release.json"
dest.write_text(json.dumps(out, indent=2) + "\n")
print(f"Updated {dest} for {out['version']} ({len(downloads)} platforms)")
