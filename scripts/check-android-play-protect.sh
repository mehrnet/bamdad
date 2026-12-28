#!/usr/bin/env bash
# Google Play Protect flags apps that request REQUEST_INSTALL_PACKAGES and
# launch the package installer for a self-downloaded APK. Android releases only
# open the release page in the browser; desktop keeps the in-app updater.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MANIFEST="${1:-$ROOT/crates/bamdad-app/android/app/src/main/AndroidManifest.xml}"

if grep -q 'android.permission.REQUEST_INSTALL_PACKAGES' "$MANIFEST"; then
    echo 'android-apk-install-permission-present' >&2
    exit 1
fi
if grep -Rq --include='*.kt' --include='*.java' --include='*.xml' \
    'application/vnd.android.package-archive' \
    "$ROOT/crates/bamdad-app/android/app/src/main"; then
    echo 'android-package-installer-intent-present' >&2
    exit 1
fi
echo 'android-play-protect-clean-ok'
