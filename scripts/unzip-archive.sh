#!/usr/bin/env bash
# Extract a zip archive with whichever tool the host provides.
#
#   ./scripts/unzip-archive.sh archive.zip destination
#
# Windows runners have no `unzip` in Git Bash, and its bundled `tar` is GNU tar,
# which cannot read zip archives. Prefer Python (always installed on the Windows
# runner) and fall back to the bundled bsdtar before GNU tar.
set -euo pipefail

zip="${1:?usage: unzip-archive.sh <zip> <destination>}"
dest="${2:?usage: unzip-archive.sh <zip> <destination>}"
mkdir -p "$dest"

if command -v unzip >/dev/null 2>&1; then
    unzip -q -o "$zip" -d "$dest"
elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import sys, zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])' \
        "$zip" "$dest"
elif command -v python >/dev/null 2>&1; then
    python -c 'import sys, zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])' \
        "$zip" "$dest"
elif command -v powershell.exe >/dev/null 2>&1 && command -v cygpath >/dev/null 2>&1; then
    zip_win="$(cygpath -w "$zip")"
    dest_win="$(cygpath -w "$dest")"
    powershell.exe -NoProfile -Command \
        "Expand-Archive -LiteralPath '$zip_win' -DestinationPath '$dest_win' -Force"
elif [[ -x /c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe ]] \
    && command -v cygpath >/dev/null 2>&1; then
    zip_win="$(cygpath -w "$zip")"
    dest_win="$(cygpath -w "$dest")"
    /c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe -NoProfile -Command \
        "Expand-Archive -LiteralPath '$zip_win' -DestinationPath '$dest_win' -Force"
elif [[ -x /c/Windows/System32/tar.exe ]]; then
    # Windows ships bsdtar here; Git Bash's own tar is GNU tar and cannot read
    # zip archives.
    /c/Windows/System32/tar.exe -xf "$zip" -C "$dest"
elif command -v tar >/dev/null 2>&1; then
    tar -xf "$zip" -C "$dest"
else
    echo "unzip-archive: no unzip, python, powershell, or bsdtar available" >&2
    exit 1
fi
