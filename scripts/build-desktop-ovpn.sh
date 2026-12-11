#!/usr/bin/env bash
# Build the Bamdad desktop OpenVPN sidecar for the current host.
#
#   scripts/build-desktop-ovpn.sh <output-dir>
#
# Produces:
#   <output-dir>/bamdad-ovpn        Go supervisor + netstack + SOCKS5
#   <output-dir>/bamdad-ovpn-core   official OpenVPN 3 Core Library host
#
# The OpenVPN 3 core is the vendored upstream tree used by Android. The two
# Android patches for the mbedTLS backend are applied here as well so desktop
# and Android stay on the same protocol/crypto code.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:?usage: build-desktop-ovpn.sh <output-dir>}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

O3="$ROOT/crates/bamdad-app/android/vendor/openvpn3"
CORE_SRC="$ROOT/crates/bamdad-ovpn-core"
GO_SRC="$ROOT/crates/bamdad-ovpn"
DEPS="$ROOT/.native-deps/openvpn3-desktop"
if command -v sha256sum >/dev/null 2>&1; then
    SHA256="sha256sum"
else
    SHA256="shasum -a 256"
fi
if [[ -z "${JOBS:-}" ]]; then
    if command -v nproc >/dev/null 2>&1; then
        JOBS="$(nproc)"
    else
        JOBS="$(sysctl -n hw.ncpu)"
    fi
fi

ASIO_VERSION=asio-1-24-0
ASIO_SHA=cbcaaba0f66722787b1a7c33afe1befb3a012b5af3ad7da7ff0f6b8c9b7a8a5b
MBEDTLS_VERSION=2.28.4
MBEDTLS_SHA=578c4dcd15bbff3f5cd56aa07cd4f850fc733634e3d5947be4f7157d5bfd81ac
LZ4_VERSION=1.8.3
LZ4_SHA=33af5936ac06536805f9745e0b6d61da606a1f8b4cc5c04dd3cbaca3b9b4fc43

if [[ ! -f "$O3/client/ovpncli.cpp" ]]; then
    echo "OpenVPN 3 sources missing at $O3" >&2
    echo "Run: git submodule update --init crates/bamdad-app/android/vendor/openvpn3" >&2
    exit 1
fi

mkdir -p "$DEPS"
if [[ ! -f "$DEPS/$ASIO_VERSION.tar.gz" ]] || \
    ! echo "$ASIO_SHA  $DEPS/$ASIO_VERSION.tar.gz" | sha256sum -c - >/dev/null 2>&1; then
    echo "Downloading $ASIO_VERSION"
    curl -fL --retry 5 --retry-all-errors -o "$DEPS/$ASIO_VERSION.tar.gz" \
        "https://github.com/chriskohlhoff/asio/archive/${ASIO_VERSION}.tar.gz"
    echo "$ASIO_SHA  $DEPS/$ASIO_VERSION.tar.gz" | $SHA256 -c -
fi
if [[ ! -d "$DEPS/asio" ]]; then
    mkdir -p "$DEPS/asio"
    tar -xf "$DEPS/$ASIO_VERSION.tar.gz" -C "$DEPS/asio" --strip-components=1
    for patch_file in "$O3"/deps/asio/patches/*.patch; do
        echo "Applying $(basename "$patch_file")"
        patch -p1 -s -d "$DEPS/asio" < "$patch_file"
    done
fi

if [[ ! -f "$DEPS/mbedtls-v$MBEDTLS_VERSION.tar.gz" ]] || \
    ! echo "$MBEDTLS_SHA  $DEPS/mbedtls-v$MBEDTLS_VERSION.tar.gz" | $SHA256 -c - >/dev/null 2>&1; then
    echo "Downloading mbedTLS $MBEDTLS_VERSION"
    curl -fL --retry 5 --retry-all-errors -o "$DEPS/mbedtls-v$MBEDTLS_VERSION.tar.gz" \
        "https://github.com/ARMmbed/mbedtls/archive/refs/tags/v${MBEDTLS_VERSION}.tar.gz"
    echo "$MBEDTLS_SHA  $DEPS/mbedtls-v$MBEDTLS_VERSION.tar.gz" | $SHA256 -c -
fi
if [[ ! -d "$DEPS/mbedtls" ]]; then
    mkdir -p "$DEPS/mbedtls"
    tar -xf "$DEPS/mbedtls-v$MBEDTLS_VERSION.tar.gz" -C "$DEPS/mbedtls" --strip-components=1
fi
if [[ ! -f "$DEPS/mbedtls-install/lib/libmbedtls.a" ]]; then
    cmake -S "$DEPS/mbedtls" -B "$DEPS/mbedtls-build" \
        -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_POLICY_VERSION_MINIMUM=3.5 \
        -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
        -DCMAKE_INSTALL_PREFIX="$DEPS/mbedtls-install" \
        -DENABLE_TESTING=OFF -DENABLE_PROGRAMS=OFF -DENABLE_ZLIB_SUPPORT=OFF \
        -DUSE_STATIC_MBEDTLS_LIBRARY=ON -DUSE_SHARED_MBEDTLS_LIBRARY=OFF
    cmake --build "$DEPS/mbedtls-build" --target install -j "$JOBS"
fi

if [[ ! -f "$DEPS/lz4-v$LZ4_VERSION.tar.gz" ]] || \
    ! echo "$LZ4_SHA  $DEPS/lz4-v$LZ4_VERSION.tar.gz" | $SHA256 -c - >/dev/null 2>&1; then
    echo "Downloading lz4 $LZ4_VERSION"
    curl -fL --retry 5 --retry-all-errors -o "$DEPS/lz4-v$LZ4_VERSION.tar.gz" \
        "https://github.com/lz4/lz4/archive/v${LZ4_VERSION}.tar.gz"
    echo "$LZ4_SHA  $DEPS/lz4-v$LZ4_VERSION.tar.gz" | $SHA256 -c -
fi
if [[ ! -d "$DEPS/lz4" ]]; then
    mkdir -p "$DEPS/lz4"
    tar -xf "$DEPS/lz4-v$LZ4_VERSION.tar.gz" -C "$DEPS/lz4" --strip-components=1
fi
if [[ ! -f "$DEPS/lz4-build/liblz4.a" ]]; then
    mkdir -p "$DEPS/lz4-build"
    cc -O3 -fPIC -I"$DEPS/lz4/lib" -c "$DEPS/lz4/lib/lz4.c" -o "$DEPS/lz4-build/lz4.o"
    cc -O3 -fPIC -I"$DEPS/lz4/lib" -c "$DEPS/lz4/lib/lz4hc.c" -o "$DEPS/lz4-build/lz4hc.o"
    ar rcs "$DEPS/lz4-build/liblz4.a" "$DEPS/lz4-build/lz4.o" "$DEPS/lz4-build/lz4hc.o"
fi

# Keep the desktop core on the same mbedTLS-compatible patch set as Android.
python3 - "$O3" <<'PY'
from pathlib import Path
import sys

source = Path(sys.argv[1])

builder = source / "openvpn/tun/builder/client.hpp"
text = builder.read_text()
old = "bool supports_epoch_data() override\n    {\n        return true;\n    }"
new = "bool supports_epoch_data() override\n    {\n        return false; /* mbedTLS has no key exporter */\n    }"
if "mbedTLS has no key exporter" not in text:
    if old not in text:
        raise SystemExit("OpenVPN 3 tun builder patch did not apply")
    builder.write_text(text.replace(old, new, 1))

proto = source / "openvpn/ssl/proto.hpp"
text = proto.read_text()
if "support_key_material_export())) enable_dynamic_tls_crypt" not in text:
    replacements = [
        (
            "dc.set_use_epoch_keys(true);",
            "dc.set_use_epoch_keys(SSLLib::SSLAPI::support_key_material_export());",
        ),
        (
            'if (CryptoAlgs::lookup("SHA256") != CryptoAlgs::NONE && CryptoAlgs::lookup("AES-256-CTR") != CryptoAlgs::NONE)',
            'if (SSLLib::SSLAPI::support_key_material_export() && CryptoAlgs::lookup("SHA256") != CryptoAlgs::NONE && CryptoAlgs::lookup("AES-256-CTR") != CryptoAlgs::NONE)',
        ),
        (
            "enable_dynamic_tls_crypt();",
            "if (SSLLib::SSLAPI::support_key_material_export()) enable_dynamic_tls_crypt();",
        ),
    ]
    for old, new in replacements:
        if old not in text:
            raise SystemExit(f"OpenVPN 3 proto patch missing pattern: {old}")
        text = text.replace(old, new, 1)
    proto.write_text(text)
PY

BUILD="$DEPS/build"
mkdir -p "$BUILD"
cmake -S "$CORE_SRC" -B "$BUILD" \
    -DCMAKE_BUILD_TYPE=Release \
    -DOPENVPN3_SOURCE="$O3" \
    -DASIO_INCLUDE_DIR="$DEPS/asio/asio/include" \
    -DMBEDTLS_INCLUDE_DIR="$DEPS/mbedtls-install/include" \
    -DMBEDTLS_LIBRARY="$DEPS/mbedtls-install/lib/libmbedtls.a" \
    -DMBEDX509_LIBRARY="$DEPS/mbedtls-install/lib/libmbedx509.a" \
    -DMBEDCRYPTO_LIBRARY="$DEPS/mbedtls-install/lib/libmbedcrypto.a" \
    -DLZ4_INCLUDE_DIR="$DEPS/lz4/lib" \
    -DLZ4_LIBRARY="$DEPS/lz4-build/liblz4.a"
cmake --build "$BUILD" --target bamdad-ovpn-core -j "$JOBS"
cp "$BUILD/bamdad-ovpn-core" "$OUT/bamdad-ovpn-core"

(
    cd "$GO_SRC"
    go mod tidy
    CGO_ENABLED=0 go build -trimpath -ldflags="-s -w" -o "$OUT/bamdad-ovpn" .
)

chmod +x "$OUT/bamdad-ovpn-core" "$OUT/bamdad-ovpn"
"$OUT/bamdad-ovpn-core" --version
ls -lh "$OUT/bamdad-ovpn" "$OUT/bamdad-ovpn-core"
