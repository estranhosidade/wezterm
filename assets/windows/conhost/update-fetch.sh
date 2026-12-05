#!/usr/bin/env bash
# Refresh the bundled Windows Terminal console-host binaries.
#
# The default is intentionally pinned. To update, pass an explicit stable
# microsoft/terminal release tag after reviewing its source and assets:
#   ./assets/windows/conhost/update-fetch.sh v1.25.3131.0
set -euo pipefail

ROOT=$(git rev-parse --show-toplevel)
cd "$ROOT"

TAG="\${1:-v1.25.3131.0}"
DEST="$ROOT/assets/windows/conhost"
WORK=$(mktemp -d "$DEST/.update.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

command -v curl >/dev/null || { echo "error: curl is required" >&2; exit 1; }
command -v python3 >/dev/null || { echo "error: python3 is required to parse GitHub release metadata" >&2; exit 1; }
command -v sha256sum >/dev/null || { echo "error: sha256sum is required" >&2; exit 1; }
command -v unzip >/dev/null || { echo "error: unzip is required" >&2; exit 1; }

API_URL="https://api.github.com/repos/microsoft/terminal/releases/tags/$TAG"
JSON="$WORK/release.json"

echo "Fetching release metadata for microsoft/terminal $TAG"
curl --fail --location --silent --show-error --retry 3 \
  -H "Accept: application/vnd.github+json" \
  -H "X-GitHub-Api-Version: 2022-11-28" \
  "$API_URL" -o "$JSON"

# Select assets by exact role, and require GitHub's SHA-256 asset digest.
# No filename guess, sed/grep over JSON, or unverified download is accepted.
mapfile -t ASSETS < <(python3 - "$JSON" "$TAG" <<'PY'
import json
import re
import sys

metadata_path, requested_tag = sys.argv[1:]
with open(metadata_path, "r", encoding="utf-8") as handle:
    release = json.load(handle)

actual_tag = release.get("tag_name")
if actual_tag != requested_tag:
    raise SystemExit(f"release tag mismatch: requested {requested_tag!r}, got {actual_tag!r}")

assets = release.get("assets") or []

def select_asset(label, pattern):
    matches = [asset for asset in assets if re.search(pattern, asset.get("name", ""), re.I)]
    if len(matches) != 1:
        names = ", ".join(asset.get("name", "<unnamed>") for asset in matches) or "<none>"
        raise SystemExit(f"expected exactly one {label} asset; found {len(matches)}: {names}")
    asset = matches[0]
    digest = asset.get("digest") or ""
    match = re.fullmatch(r"sha256:([0-9a-fA-F]{64})", digest)
    if not match:
        raise SystemExit(
            f"{label} asset {asset.get('name')} has no GitHub SHA-256 digest; refusing unverified download"
        )
    url = asset.get("browser_download_url") or ""
    if not url.startswith("https://github.com/microsoft/terminal/releases/download/"):
        raise SystemExit(f"{label} asset has an unexpected download URL: {url!r}")
    return asset["name"], url, match.group(1).lower()

console = select_asset("x64 console archive", r"_x64\.zip$")
conpty = select_asset("ConPTY NuGet package", r"ConPTY[^/]*\.nupkg$")
for item in (console, conpty):
    print("\t".join(item))
PY
)

if [[ \${#ASSETS[@]} -ne 2 ]]; then
  echo "error: release metadata did not resolve exactly two required assets" >&2
  exit 1
fi

IFS=$'\t' read -r ZIP_NAME ZIP_URL ZIP_SHA <<<"\${ASSETS[0]}"
IFS=$'\t' read -r NUPKG_NAME NUPKG_URL NUPKG_SHA <<<"\${ASSETS[1]}"

echo "Downloading $ZIP_NAME"
curl --fail --location --silent --show-error --retry 3 "$ZIP_URL" -o "$WORK/terminal-x64.zip"
echo "$ZIP_SHA  $WORK/terminal-x64.zip" | sha256sum --check --status

echo "Downloading $NUPKG_NAME"
curl --fail --location --silent --show-error --retry 3 "$NUPKG_URL" -o "$WORK/conpty.nupkg"
echo "$NUPKG_SHA  $WORK/conpty.nupkg" | sha256sum --check --status

mkdir -p "$WORK/extracted"
unzip -j -o "$WORK/terminal-x64.zip" \
  'terminal-*/OpenConsole.exe' \
  'terminal-*/OpenConsoleProxy.dll' \
  -d "$WORK/extracted" >/dev/null
unzip -j -o "$WORK/conpty.nupkg" \
  'runtimes/win-x64/native/conpty.dll' \
  -d "$WORK/extracted" >/dev/null

# Validate PE32+ x64 images and the COM proxy CLSID before replacing any
# checked-in binary. GUID bytes are in the PE/COM mixed-endian representation.
python3 - "$WORK/extracted" <<'PY'
from pathlib import Path
import sys

directory = Path(sys.argv[1])
required = ("OpenConsole.exe", "OpenConsoleProxy.dll", "conpty.dll")
proxy_clsid = bytes.fromhex("52 DE 71 31 FA 6E EF 4A 8A 9F D0 2B D6 7E 7A 4F")

for name in required:
    path = directory / name
    if not path.is_file() or path.stat().st_size < 4096:
        raise SystemExit(f"invalid or missing runtime asset: {path}")
    data = path.read_bytes()
    if data[:2] != b"MZ" or len(data) < 0x40:
        raise SystemExit(f"{name} is not a valid PE image")
    pe_offset = int.from_bytes(data[0x3C:0x40], "little")
    if pe_offset + 6 > len(data) or data[pe_offset:pe_offset + 4] != b"PE\0\0":
        raise SystemExit(f"{name} has no valid PE header")
    machine = int.from_bytes(data[pe_offset + 4:pe_offset + 6], "little")
    if machine != 0x8664:
        raise SystemExit(f"{name} is not x64 (PE machine 0x{machine:04x})")

proxy = (directory / "OpenConsoleProxy.dll").read_bytes()
if proxy_clsid not in proxy:
    raise SystemExit("OpenConsoleProxy.dll does not embed the expected Windows Terminal Release proxy CLSID")

print("Validated x64 PE files and OpenConsoleProxy CLSID:")
for name in required:
    print(f"  {name}: {(directory / name).stat().st_size} bytes")
PY

# All downloads and checks succeeded. Replace the three assets only now.
for name in OpenConsole.exe OpenConsoleProxy.dll conpty.dll; do
  mv -f "$WORK/extracted/$name" "$DEST/$name"
done

echo "Updated $DEST from microsoft/terminal $TAG (SHA-256 verified)."
