#!/usr/bin/env bash
# Patch the vendored AmneziaWG Gradle/CMake files for Android 16 KiB pages.
#
# The vendored submodule is read-only for this repository. The native CI jobs
# call this before Gradle so the Go c-shared library and its C helpers link
# with 16 KiB-aligned LOAD segments.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
GRADLE="$ROOT/crates/bamdad-app/android/vendor/amneziawg-android/tunnel/build.gradle.kts"
CMAKE="$ROOT/crates/bamdad-app/android/vendor/amneziawg-android/tunnel/tools/CMakeLists.txt"

if [[ ! -f "$GRADLE" || ! -f "$CMAKE" ]]; then
    echo "patch-android-16k: AmneziaWG submodule is not checked out" >&2
    exit 1
fi

python3 - "$GRADLE" <<'PY'
from pathlib import Path
import sys

path = Path(sys.argv[1])
text = path.read_text()
needle = '                    arguments("-DGRADLE_USER_HOME=${project.gradle.gradleUserHomeDir}")\n'
if '"max-page-size=16384"' not in text:
    if needle not in text:
        raise SystemExit("patch-android-16k: unexpected AmneziaWG Gradle layout")
    replacement = needle + (
        '                    arguments("-DCMAKE_SHARED_LINKER_FLAGS=-Wl,-z,max-page-size=16384")\n'
        '                    arguments("-DCMAKE_EXE_LINKER_FLAGS=-Wl,-z,max-page-size=16384")\n'
    )
    path.write_text(text.replace(needle, replacement, 1))
PY

if ! grep -q "max-page-size=16384" "$CMAKE"; then
    sed -i '/add_link_options(LINKER:--build-id=none)/a add_link_options(-Wl,-z,max-page-size=16384)' "$CMAKE"
fi

python3 - "$CMAKE" <<'PY2'
from pathlib import Path
import sys

path = Path(sys.argv[1])
text = path.read_text()
old = "LDFLAGS=${CMAKE_SHARED_LINKER_FLAGS}"
new = old + " -Wl,-z,max-page-size=16384"
if new not in text:
    if old not in text:
        raise SystemExit("patch-android-16k: unexpected AmneziaWG CMake layout")
    path.write_text(text.replace(old, new, 1))
PY2

MAKEFILE="$ROOT/crates/bamdad-app/android/vendor/amneziawg-android/tunnel/tools/libwg-go/Makefile"
python3 - "$MAKEFILE" <<'PY3'
from pathlib import Path
import sys

path = Path(sys.argv[1])
text = path.read_text()
old = '-ldflags="-X github.com/amnezia-vpn/amneziawg-go/ipc.socketDirectory=/data/data/$(ANDROID_PACKAGE_NAME)/cache/amneziawg -buildid="'
new = '-ldflags="-X github.com/amnezia-vpn/amneziawg-go/ipc.socketDirectory=/data/data/$(ANDROID_PACKAGE_NAME)/cache/amneziawg -buildid= -extldflags=-Wl,-z,max-page-size=16384"'
if new not in text:
    if old not in text:
        raise SystemExit("patch-android-16k: unexpected AmneziaWG Makefile layout")
    path.write_text(text.replace(old, new, 1))
PY3

echo "patched AmneziaWG for 16 KiB page alignment"
