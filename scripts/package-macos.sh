#!/usr/bin/env bash
# Build an unsigned (ad-hoc signed) macOS app bundle and DMG.
#
#   scripts/package-macos.sh <bamdad-binary> <dist-dir> <version> [arch]
#
# The bundle is self-contained: Bamdad, the privileged helper, tun2socks and
# both proxy cores live inside it. Ad-hoc signatures are required on Apple
# silicon but use no developer certificate, so the download is still unsigned
# in the Gatekeeper sense and needs the usual right-click-Open approval.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_BIN="${1:?usage: package-macos.sh <bamdad-binary> <dist-dir> <version> [arch]}"
DIST="${2:?usage: package-macos.sh <bamdad-binary> <dist-dir> <version> [arch]}"
VERSION="${3:?usage: package-macos.sh <bamdad-binary> <dist-dir> <version> [arch]}"
VERSION="${VERSION#v}"
ARCH="${4:-$(uname -m)}"
# Accept either "aarch64" or a matrix name such as "macos-aarch64".
ARCH="${ARCH#macos-}"

[[ "$(uname -s)" == "Darwin" ]] || {
    echo "package-macos: this script must run on macOS" >&2
    exit 1
}
[[ -f "$APP_BIN" ]] || {
    echo "package-macos: app binary not found: $APP_BIN" >&2
    exit 1
}

mkdir -p "$DIST"
DIST="$(cd "$DIST" && pwd)"
APP="$DIST/Bamdad.app"
ICONSET="$DIST/Bamdad.iconset"
STAGE="$DIST/dmg-stage"

rm -rf "$APP" "$ICONSET" "$STAGE"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/bin/assets"

echo "--- staging the app bundle"
cp "$APP_BIN" "$APP/Contents/MacOS/bamdad"
cp "$ROOT/target/release/bamdad-tun-helper" "$APP/Contents/MacOS/bamdad-tun-helper"
"$ROOT/scripts/fetch-desktop-tun2socks.sh" "$APP/Contents/MacOS"
BAMDAD_CORE_DIR="$APP/Contents/Resources" "$ROOT/scripts/fetch-xray.sh"
BAMDAD_CORE_DIR="$APP/Contents/Resources" "$ROOT/scripts/fetch-singbox.sh"
cp "$ROOT/target/release/bamdad-wg" "$APP/Contents/Resources/bin/bamdad-wg"
if [[ -f "$ROOT/target/release/bamdad-ovpn" ]]; then
    cp "$ROOT/target/release/bamdad-ovpn" "$APP/Contents/Resources/bin/bamdad-ovpn"
    cp "$ROOT/target/release/bamdad-ovpn-core" "$APP/Contents/Resources/bin/bamdad-ovpn-core"
fi
if [[ -d "$APP/Contents/Resources/assets" ]]; then
    cp -a "$APP/Contents/Resources/assets/." "$APP/Contents/Resources/bin/assets/"
    rm -rf "$APP/Contents/Resources/assets"
fi

echo "--- generating the icon"
cp "$ROOT/assets/icons/bamdad-1024.png" "$APP/Contents/Resources/bamdad-1024.png"
mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$ROOT/assets/icons/bamdad-1024.png" \
        --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
    sips -z "$((size * 2))" "$((size * 2))" "$ROOT/assets/icons/bamdad-1024.png" \
        --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Bamdad.icns"
rm -rf "$ICONSET"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>Bamdad</string>
    <key>CFBundleDisplayName</key>
    <string>Bamdad</string>
    <key>CFBundleIdentifier</key>
    <string>com.mehrnet.bamdad</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleExecutable</key>
    <string>bamdad</string>
    <key>CFBundleIconFile</key>
    <string>Bamdad</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>NSHumanReadableCopyright</key>
    <string>MIT licensed. Copyright the Bamdad contributors.</string>
</dict>
</plist>
PLIST
printf 'APPL????' > "$APP/Contents/PkgInfo"

echo "--- signing (ad-hoc)"
for binary in bamdad bamdad-tun-helper bamdad-tun2socks; do
    codesign --force --sign - "$APP/Contents/MacOS/$binary"
done
for binary in xray sing-box bamdad-wg bamdad-ovpn bamdad-ovpn-core; do
    if [[ -f "$APP/Contents/Resources/bin/$binary" ]]; then
        codesign --force --sign - "$APP/Contents/Resources/bin/$binary"
    fi
done
codesign --force --sign - "$APP"
codesign --verify --deep --strict "$APP"

echo "--- checking the bundle runs"
"$APP/Contents/MacOS/bamdad" --version

echo "--- building the DMG"
mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
hdiutil create -quiet -volname "Bamdad $VERSION" -srcfolder "$STAGE" \
    -ov -format UDZO "$DIST/bamdad-${VERSION}-macos-${ARCH}.dmg"
rm -rf "$STAGE"
tar -czf "$DIST/bamdad-${VERSION}-macos-${ARCH}.tar.gz" -C "$DIST" Bamdad.app
rm -rf "$APP"
ls -lh "$DIST"/bamdad-*"${VERSION}"-macos-"${ARCH}"*
