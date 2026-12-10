#!/usr/bin/env bash
# Fetch the Wintun userspace DLL that xjasonlyu/tun2socks loads on Windows.
#
#   scripts/fetch-wintun.sh <output-dir>
#
# Wintun is MIT-licensed; the DLL is shipped next to bamdad-tun2socks.exe and
# the release archive includes its LICENSE.
set -euo pipefail

OUT="${1:?usage: fetch-wintun.sh <output-dir>}"
VERSION="${WINTUN_VERSION:-0.14.1}"
# sha256 of https://www.wintun.net/builds/wintun-0.14.1.zip
SHA256="${WINTUN_SHA256:-07c256185d6ee3652e09fa55c0b673e2624b565e02c4b9091c79ca7d2f24ef51}"

mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

curl -fL --retry 3 -o "$tmp/wintun.zip" "https://www.wintun.net/builds/wintun-$VERSION.zip"
if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$tmp/wintun.zip" | cut -d' ' -f1)"
else
    actual="$(shasum -a 256 "$tmp/wintun.zip" | cut -d' ' -f1)"
fi
if [[ "$actual" != "$SHA256" ]]; then
    echo "fetch-wintun: checksum mismatch for wintun-$VERSION.zip" >&2
    echo "  expected $SHA256" >&2
    echo "  actual   $actual" >&2
    exit 1
fi

if command -v unzip >/dev/null 2>&1; then
    unzip -q "$tmp/wintun.zip" -d "$tmp/extract"
elif command -v python3 >/dev/null 2>&1; then
    mkdir -p "$tmp/extract"
    python3 -c 'import sys, zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])' \
        "$tmp/wintun.zip" "$tmp/extract"
elif command -v python >/dev/null 2>&1; then
    mkdir -p "$tmp/extract"
    python -c 'import sys, zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])' \
        "$tmp/wintun.zip" "$tmp/extract"
elif command -v powershell.exe >/dev/null 2>&1 && command -v cygpath >/dev/null 2>&1; then
    mkdir -p "$tmp/extract"
    zip_win="$(cygpath -w "$tmp/wintun.zip")"
    dest_win="$(cygpath -w "$tmp/extract")"
    powershell.exe -NoProfile -Command \
        "Expand-Archive -LiteralPath '$zip_win' -DestinationPath '$dest_win' -Force"
elif [[ -x /c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe ]] \
    && command -v cygpath >/dev/null 2>&1; then
    mkdir -p "$tmp/extract"
    zip_win="$(cygpath -w "$tmp/wintun.zip")"
    dest_win="$(cygpath -w "$tmp/extract")"
    /c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe -NoProfile -Command \
        "Expand-Archive -LiteralPath '$zip_win' -DestinationPath '$dest_win' -Force"
elif [[ -x /c/Windows/System32/tar.exe ]]; then
    # Windows ships bsdtar here; Git Bash's own tar is GNU tar and cannot read
    # zip archives.
    mkdir -p "$tmp/extract"
    /c/Windows/System32/tar.exe -xf "$tmp/wintun.zip" -C "$tmp/extract"
elif command -v tar >/dev/null 2>&1; then
    mkdir -p "$tmp/extract"
    tar -xf "$tmp/wintun.zip" -C "$tmp/extract"
else
    echo 'fetch-wintun: neither unzip, python, powershell, nor bsdtar is available' >&2
    exit 1
fi
cp "$tmp/extract/wintun/bin/amd64/wintun.dll" "$OUT/wintun.dll"
cp "$tmp/extract/wintun/LICENSE.txt" "$OUT/WINTUN-LICENSE.txt"
ls -lh "$OUT/wintun.dll"
