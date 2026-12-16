#!/usr/bin/env bash
# Install Bamdad's userspace WireGuard/AmneziaWG probe into the vendored
# amneziawg-go package. The probe reuses the library the app already loads, so
# it adds no second Go runtime or APK payload.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LIBWG="$ROOT/crates/bamdad-app/android/vendor/amneziawg-android/tunnel/tools/libwg-go"
SOURCE="$ROOT/crates/bamdad-app/android/native-probe"

if [[ ! -d "$LIBWG" ]]; then
    echo "patch-amneziawg-probe: AmneziaWG submodule is not checked out" >&2
    exit 1
fi

cp "$SOURCE/probe.go" "$LIBWG/probe.go"
cp "$SOURCE/probe_cgo.go" "$LIBWG/probe_cgo.go"

if ! grep -q "Bamdad userspace WireGuard/AmneziaWG probe bridge" "$LIBWG/jni.c"; then
    printf '\n' >> "$LIBWG/jni.c"
    cat "$SOURCE/probe_jni.inc" >> "$LIBWG/jni.c"
fi

# //export is only honoured in a file that imports "C", so put the bridge in
# api-android.go instead of the netstack file.
if ! grep -q "Bamdad userspace WireGuard/AmneziaWG probe bridge" "$LIBWG/api-android.go"; then
    printf '\n' >> "$LIBWG/api-android.go"
    cat "$SOURCE/probe_api.inc" >> "$LIBWG/api-android.go"
fi

# netstack drags in gVisor (already listed by amneziawg-go). Let Go resolve the
# exact module graph on the CI runner instead of hand-maintaining go.sum.
if ! grep -q "gvisor.dev/gvisor" "$LIBWG/go.mod"; then
    (
        cd "$LIBWG"
        GOTOOLCHAIN=local go mod tidy
    )
fi

echo "patched AmneziaWG with the userspace probe"
