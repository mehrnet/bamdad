#!/usr/bin/env bash
# Copy the MSVC runtime that matches the toolset that built the OpenVPN core.
#
#   scripts/fetch-msvc-runtime.sh <dest-dir> [core-exe]
#
# GitHub's Windows images keep several Visual Studio redistributables around
# (including old 14.2x "cloudtest" copies). Picking one with `find | head -1`
# shipped an msvcp140.dll older than the STL the core was compiled against;
# the probe still worked, but constructing the OpenVPN client crashed in
# MSVCP140's mutex code on every other machine. This picks the newest
# redistributable and fails when it is older than the core's linker version.
set -euo pipefail

DEST="${1:?usage: fetch-msvc-runtime.sh <dest-dir> [core-exe]}"
CORE="${2:-}"

case "$(uname -s)" in
    MINGW* | MSYS* | CYGWIN*) ;;
    *)
        echo 'fetch-msvc-runtime: this script must run in Git Bash on Windows' >&2
        exit 1
        ;;
esac

mkdir -p "$DEST"
DEST="$(cd "$DEST" && pwd)"

candidates="$(mktemp)"
trap 'rm -f "$candidates"' EXIT
for root in "/c/Program Files/Microsoft Visual Studio" \
    "/c/Program Files (x86)/Microsoft Visual Studio"; do
    [ -d "$root" ] || continue
    while IFS= read -r dir; do
        [ -f "$dir/msvcp140.dll" ] || continue
        version="$(printf '%s\n' "$dir" |
            sed -n 's#.*/VC/Redist/MSVC/\([0-9][0-9.]*\)/x64/Microsoft\.VC[0-9]*\.CRT$#\1#p')"
        [ -n "$version" ] || continue
        printf '%s\t%s\n' "$version" "$dir" >>"$candidates"
    done < <(find "$root" -type d -path '*VC/Redist/MSVC/*/x64/Microsoft.VC*.CRT' 2>/dev/null)
done

CRT_DIR=""
if [ -s "$candidates" ]; then
    # Highest redist version; for a tie prefer the newer VC14x runtime
    # directory (VC143 over VC142).
    CRT_DIR="$(sort -V -k1,1 -k2,2 "$candidates" | tail -1 | cut -f2-)"
fi
if [ -z "$CRT_DIR" ]; then
    echo 'fetch-msvc-runtime: no Visual C++ redistributable found' >&2
    exit 1
fi

echo "fetch-msvc-runtime: using $CRT_DIR"
cp "$CRT_DIR"/*.dll "$DEST"/

[ -n "$CORE" ] || exit 0

python_bin="${PYTHON_BIN:-python}"
command -v "$python_bin" >/dev/null 2>&1 || python_bin=python3

win_dll="$(cygpath -w "$DEST/msvcp140.dll")"
ps1="$(mktemp --suffix=.ps1)"
cat >"$ps1" <<'PS1'
param([string]$Path)
$info = (Get-Item -LiteralPath $Path).VersionInfo
"{0}.{1}" -f $info.FileMajorPart, $info.FileMinorPart
PS1
runtime_version="$("powershell" -NoProfile -NonInteractive -ExecutionPolicy Bypass \
    -File "$(cygpath -w "$ps1")" -Path "$win_dll" | tr -d '\r' | tail -1)"
rm -f "$ps1"

linker_version="$("$python_bin" - "$CORE" <<'PY'
import struct
import sys

data = open(sys.argv[1], "rb").read()
pe = struct.unpack_from("<I", data, 0x3C)[0]
# OptionalHeader starts after the PE signature and the 20-byte COFF header.
print(f"{data[pe + 24 + 2]}.{data[pe + 24 + 3]}")
PY
)"

if [ -z "$runtime_version" ] || [ -z "$linker_version" ]; then
    echo "fetch-msvc-runtime: could not read versions (runtime='$runtime_version' linker='$linker_version')" >&2
    exit 1
fi
IFS=. read -r runtime_major runtime_minor <<<"$runtime_version"
IFS=. read -r linker_major linker_minor <<<"$linker_version"
if [ "$runtime_major" -lt "$linker_major" ] ||
    { [ "$runtime_major" -eq "$linker_major" ] && [ "$runtime_minor" -lt "$linker_minor" ]; }; then
    echo "fetch-msvc-runtime: bundled runtime $runtime_version is older than the core toolset $linker_version" >&2
    echo 'fetch-msvc-runtime: the OpenVPN core would crash in MSVCP140 on another machine' >&2
    exit 1
fi
echo "fetch-msvc-runtime: msvcp140 $runtime_version >= toolset $linker_version"
