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
# on a separately installed Visual C++ package. The helper picks the newest
# redist and refuses one older than the core's toolset.
if [[ -f "$ROOT/target/release/bamdad-ovpn-core.exe" ]]; then
    "$ROOT/scripts/fetch-msvc-runtime.sh" "$PACKAGE" "$ROOT/target/release/bamdad-ovpn-core.exe"
else
    "$ROOT/scripts/fetch-msvc-runtime.sh" "$PACKAGE"
fi
cp "$PACKAGE"/*.dll "$PACKAGE/bin/"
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

echo "--- building the portable zip"
ZIP="$DIST/bamdad-${VERSION}-windows-x86_64.zip"
# Windows Defender/indexers can hold a freshly downloaded core for a moment.
# Retry instead of publishing a release without its portable archive.
zip_ok=0
for attempt in 1 2 3 4; do
    rm -f "$ZIP"
    if powershell -NoProfile -NonInteractive -Command \
        "Compress-Archive -Force -ErrorAction Stop -Path '$(cygpath -w "$PACKAGE")\*' -DestinationPath '$(cygpath -w "$ZIP")'"; then
        zip_ok=1
        break
    fi
    echo "package-windows: zip attempt $attempt failed; retrying" >&2
    sleep 3
done
if [[ "$zip_ok" != 1 || ! -s "$ZIP" ]]; then
    echo "package-windows: could not build $ZIP" >&2
    exit 1
fi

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

# Smoke after packaging: running the binaries earlier can leave them locked by
# an antivirus scan when Compress-Archive reads them.
"$PACKAGE/bamdad.exe" --version
if [[ -f "$PACKAGE/bin/bamdad-ovpn-core.exe" ]]; then
    "$PACKAGE/bin/bamdad-ovpn-core.exe" --version
    "$PACKAGE/bin/bamdad-ovpn.exe" --config "$PACKAGE/does-not-exist.ovpn" \
        --socks-port 0 --stats-port 0 >/dev/null 2>&1 || true
fi

rm -rf "$PACKAGE"
ls -lh "$DIST"/bamdad-"${VERSION}"-windows-x86_64*
