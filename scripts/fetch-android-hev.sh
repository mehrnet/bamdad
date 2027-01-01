#!/usr/bin/env bash
# Build heiher/hev-socks5-tunnel as an in-process JNI library for Android.
#
#   scripts/fetch-android-hev.sh <jniLibs-dir> [abi ...]
#
# The C tunnel replaces the separate Go xjasonlyu/tun2socks subprocess on
# Android: it owns the VpnService fd in the app process, avoids a second Go
# runtime/process and uses the same lightweight forwarder as v2rayNG.
set -euo pipefail

OUT="${1:?usage: fetch-android-hev.sh <jniLibs-dir> [abi ...]}"
shift || true
ABIS=("$@")
if [ "${#ABIS[@]}" -eq 0 ]; then
    ABIS=(arm64-v8a x86_64)
fi

VERSION="${HEV_SOCKS5_TUNNEL_VERSION:-2.21.0}"
: "${ANDROID_NDK_HOME:?set ANDROID_NDK_HOME}"

NDK_BUILD="$ANDROID_NDK_HOME/ndk-build"
if [[ ! -x "$NDK_BUILD" ]]; then
    echo "hev: ndk-build not found at $NDK_BUILD" >&2
    exit 1
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "Building hev-socks5-tunnel $VERSION for ${ABIS[*]}"
git clone -q --recursive --depth 1 --branch "$VERSION" \
    https://github.com/heiher/hev-socks5-tunnel "$tmp/hev"

mkdir -p "$tmp/jni" "$tmp/libs" "$tmp/obj"
ln -s "$tmp/hev" "$tmp/jni/hev-socks5-tunnel"
# The upstream Android.mk builds the shared JNI library and a standalone
# executable; build only the shared library used by the app.
echo 'include $(call all-subdir-makefiles)' > "$tmp/jni/Android.mk"

(
    cd "$tmp"
    "$NDK_BUILD" \
        NDK_PROJECT_PATH=. \
        APP_BUILD_SCRIPT=jni/Android.mk \
        APP_MODULES=hev-socks5-tunnel \
        "APP_ABI=${ABIS[*]}" \
        APP_PLATFORM=android-26 \
        NDK_LIBS_OUT="$tmp/libs" \
        NDK_OUT="$tmp/obj" \
        "APP_CFLAGS=-O3 -DPKGNAME=com/mehrnet/bamdad -DCLSNAME=HevTunnel" \
        "APP_LDFLAGS=-Wl,--build-id=none -Wl,--hash-style=gnu -Wl,-z,max-page-size=16384 -Wl,-z,common-page-size=16384"
)

for abi in "${ABIS[@]}"; do
    src="$tmp/libs/$abi/libhev-socks5-tunnel.so"
    if [[ ! -f "$src" ]]; then
        echo "hev: missing $src" >&2
        find "$tmp/libs" -type f -print >&2 || true
        exit 1
    fi
    mkdir -p "$OUT/$abi"
    cp "$src" "$OUT/$abi/libbamdad_hev.so"
done

echo "Android hev tunnel libraries:"
find "$OUT" -name 'libbamdad_hev.so' -printf '  %P (%s bytes)\n' | sort
