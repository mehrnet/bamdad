#!/usr/bin/env bash
# Build the portable Windows zip and the unsigned per-user installer.
#
#   scripts/package-windows.sh <bamdad.exe> <dist-dir> <version>
#
# Runs in Git Bash on a Windows runner. The installer is built with the Inno
# Setup that ships on the GitHub Windows image, so no signing key is needed.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_BIN="${1:?usage: package-windows.sh <bamdad.exe> <dist-dir> <version>}"
DIST="${2:?usage: package-windows.sh <bamdad.exe> <dist-dir> <version>}"
VERSION="${3:?usage: package-windows.sh <bamdad.exe> <dist-dir> <version>}"
VERSION="${VERSION#v}"

[[ "$(uname -s)" == MINGW* || "$(uname -s)" == MSYS* || "$(uname -s)" == CYGWIN* ]] || {
    echo "package-windows: this script must run in Git Bash on Windows" >&2
    exit 1
}
[[ -f "$APP_BIN" ]] || {
    echo "package-windows: app binary not found: $APP_BIN" >&2
    exit 1
}

mkdir -p "$DIST"
DIST="$(cd "$DIST" && pwd)"
PACKAGE="$DIST/bamdad-package"
rm -rf "$PACKAGE"
mkdir -p "$PACKAGE/bin/assets"

echo "--- staging the portable package"
cp "$APP_BIN" "$PACKAGE/bamdad.exe"

# The OpenVPN core links the shared MSVC runtime. Ship the redistributable
# next to the app and the sidecar so a clean Windows install does not depend
# on a separately installed Visual C++ package.
CRT_DIR="$(find "/c/Program Files/Microsoft Visual Studio" -type d \
    -path '*VC/Redist/MSVC/*/x64/Microsoft.VC*.CRT' 2>/dev/null | head -1)"
if [[ -n "$CRT_DIR" ]]; then
    cp "$CRT_DIR"/*.dll "$PACKAGE/" 2>/dev/null || true
    cp "$CRT_DIR"/*.dll "$PACKAGE/bin/" 2>/dev/null || true
else
    echo "package-windows: warning: Visual C++ redistributable not found" >&2
fi
cp "$ROOT/target/release/bamdad-tun-helper.exe" "$PACKAGE/bamdad-tun-helper.exe"
"$ROOT/scripts/fetch-desktop-tun2socks.sh" "$PACKAGE"
"$ROOT/scripts/fetch-wintun.sh" "$PACKAGE"
BAMDAD_CORE_DIR="$PACKAGE" "$ROOT/scripts/fetch-xray.sh"
BAMDAD_CORE_DIR="$PACKAGE" "$ROOT/scripts/fetch-singbox.sh"
cp "$ROOT/target/release/bamdad-wg.exe" "$PACKAGE/bin/bamdad-wg.exe"
if [[ -f "$ROOT/target/release/bamdad-ovpn.exe" ]]; then
    cp "$ROOT/target/release/bamdad-ovpn.exe" "$PACKAGE/bin/bamdad-ovpn.exe"
    cp "$ROOT/target/release/bamdad-ovpn-core.exe" "$PACKAGE/bin/bamdad-ovpn-core.exe"
fi
if [[ -d "$PACKAGE/assets" ]]; then
    cp -a "$PACKAGE/assets/." "$PACKAGE/bin/assets/"
    rm -rf "$PACKAGE/assets"
fi
cp "$ROOT/assets/icons/bamdad.ico" "$PACKAGE/bamdad.ico"

"$PACKAGE/bamdad.exe" --version
if [[ -f "$PACKAGE/bin/bamdad-ovpn-core.exe" ]]; then
    "$PACKAGE/bin/bamdad-ovpn-core.exe" --version
    "$PACKAGE/bin/bamdad-ovpn.exe" --config "$PACKAGE/does-not-exist.ovpn"         --socks-port 0 --stats-port 0 >/dev/null 2>&1 || true
fi

echo "--- building the portable zip"
powershell -NoProfile -Command \
    "Compress-Archive -Force -Path '$(cygpath -w "$PACKAGE")\*' -DestinationPath '$(cygpath -w "$DIST/bamdad-${VERSION}-windows-x86_64.zip")'"

echo "--- building the Inno Setup installer"
ISCC="${ISCC:-/c/Program Files (x86)/Inno Setup 6/ISCC.exe}"
[[ -f "$ISCC" ]] || {
    echo "package-windows: ISCC not found at $ISCC" >&2
    exit 1
}
SCRIPT="$(cygpath -w "$ROOT/packaging/windows/bamdad.iss")"
SOURCE_WIN="$(cygpath -w "$PACKAGE")"
DIST_WIN="$(cygpath -w "$DIST")"
echo "ISCC $SCRIPT (version $VERSION)"
# Git Bash rewrites arguments that start with '/' into paths; keep the /D
# defines verbatim for Inno Setup.
MSYS2_ARG_CONV_EXCL='*' "$ISCC" \
    "/DAppVersion=$VERSION" \
    "/DSourceDir=$SOURCE_WIN" \
    "/DOutputDir=$DIST_WIN" \
    "$SCRIPT"

rm -rf "$PACKAGE"
ls -lh "$DIST"/bamdad-"${VERSION}"-windows-x86_64*
