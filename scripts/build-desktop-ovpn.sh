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

WINDOWS=0
case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*) WINDOWS=1 ;;
esac
EXE=""
LIB_SUFFIX="a"
MBEDTLS_PREFIX="lib"
CMAKE_CONFIG_ARG=""
if [[ "$WINDOWS" == "1" ]]; then
    EXE=".exe"
    LIB_SUFFIX="lib"
    MBEDTLS_PREFIX=""
    CMAKE_CONFIG_ARG="Release"
fi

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
    if command -v patch >/dev/null 2>&1; then
        for patch_file in "$O3"/deps/asio/patches/*.patch; do
            echo "Applying $(basename "$patch_file")"
            patch -p1 -s -d "$DEPS/asio" < "$patch_file"
        done
    else
        # Git for Windows does not always ship GNU patch.
        (cd "$DEPS/asio" && git init -q)
        for patch_file in "$O3"/deps/asio/patches/*.patch; do
            echo "Applying $(basename "$patch_file")"
            git -C "$DEPS/asio" apply -p1 "$patch_file"
        done
    fi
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
if [[ ! -f "$DEPS/mbedtls-install/lib/${MBEDTLS_PREFIX}mbedtls.$LIB_SUFFIX" ]]; then
    cmake -S "$DEPS/mbedtls" -B "$DEPS/mbedtls-build" \
        -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_POLICY_VERSION_MINIMUM=3.5 \
        -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
        -DCMAKE_INSTALL_PREFIX="$DEPS/mbedtls-install" \
        -DENABLE_TESTING=OFF -DENABLE_PROGRAMS=OFF -DENABLE_ZLIB_SUPPORT=OFF \
        -DUSE_STATIC_MBEDTLS_LIBRARY=ON -DUSE_SHARED_MBEDTLS_LIBRARY=OFF
    if [[ -n "$CMAKE_CONFIG_ARG" ]]; then
        cmake --build "$DEPS/mbedtls-build" --target install -j "$JOBS" --config "$CMAKE_CONFIG_ARG"
    else
        cmake --build "$DEPS/mbedtls-build" --target install -j "$JOBS"
    fi
fi
MBEDTLS_LIB="$DEPS/mbedtls-install/lib/${MBEDTLS_PREFIX}mbedtls.$LIB_SUFFIX"
MBEDX509_LIB="$DEPS/mbedtls-install/lib/${MBEDTLS_PREFIX}mbedx509.$LIB_SUFFIX"
MBEDCRYPTO_LIB="$DEPS/mbedtls-install/lib/${MBEDTLS_PREFIX}mbedcrypto.$LIB_SUFFIX"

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
if [[ "$WINDOWS" == "1" ]]; then
    if ! find "$DEPS/lz4-build" \( -name 'lz4*.lib' -o -name 'liblz4*.a' \) | grep -q .; then
        LZ4_SOURCE="$DEPS/lz4"
        if [[ ! -f "$LZ4_SOURCE/CMakeLists.txt" && -f "$LZ4_SOURCE/contrib/cmake_unofficial/CMakeLists.txt" ]]; then
            LZ4_SOURCE="$LZ4_SOURCE/contrib/cmake_unofficial"
        fi
        cmake -S "$LZ4_SOURCE" -B "$DEPS/lz4-build" \
            -DCMAKE_BUILD_TYPE=Release \
            -DCMAKE_POLICY_VERSION_MINIMUM=3.5 \
            -DBUILD_SHARED_LIBS=OFF \
            -DLZ4_BUILD_CLI=OFF \
            -DLZ4_BUILD_LEGACY_LZ4C=OFF
        if [[ -n "$CMAKE_CONFIG_ARG" ]]; then
            cmake --build "$DEPS/lz4-build" --target lz4_static --config "$CMAKE_CONFIG_ARG"
        else
            cmake --build "$DEPS/lz4-build" --target lz4_static
        fi
    fi
    LZ4_LIB="$(find "$DEPS/lz4-build" \( -name 'lz4*.lib' -o -name 'liblz4*.a' \) | head -1)"
elif [[ ! -f "$DEPS/lz4-build/liblz4.a" ]]; then
    mkdir -p "$DEPS/lz4-build"
    cc -O3 -fPIC -I"$DEPS/lz4/lib" -c "$DEPS/lz4/lib/lz4.c" -o "$DEPS/lz4-build/lz4.o"
    cc -O3 -fPIC -I"$DEPS/lz4/lib" -c "$DEPS/lz4/lib/lz4hc.c" -o "$DEPS/lz4-build/lz4hc.o"
    ar rcs "$DEPS/lz4-build/liblz4.a" "$DEPS/lz4-build/lz4.o" "$DEPS/lz4-build/lz4hc.o"
    LZ4_LIB="$DEPS/lz4-build/liblz4.a"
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

# Optional native-TUN diagnostics. The packet logs tell us whether the helper
# delivered plain IP, whether the OpenVPN client saw it, and whether the
# transport accepted the encrypted packet.
if [[ "${BAMDAD_DEBUG_TUN:-0}" == "1" ]]; then
    python3 - "$O3" <<'PY'
from pathlib import Path
import sys

source = Path(sys.argv[1])

tunio = source / "openvpn/tun/tunio.hpp"
text = tunio.read_text()
old = """                if (!tun_prefix)
                {
                    read_handler->tun_read_handler(pfp);
                }"""
new = """                if (!tun_prefix)
                {
                    static int logged_packets = 0;
                    if (logged_packets < 10)
                    {
                        ++logged_packets;
                        OPENVPN_LOG("TUN packet #" << logged_packets << " size=" << bytes_recvd
                                    << " byte0=0x" << std::hex
                                    << static_cast<int>(pfp->buf[0]) << std::dec);
                    }
                    read_handler->tun_read_handler(pfp);
                }"""
if old in text and "TUN packet #" not in text:
    tunio.write_text(text.replace(old, new, 1))

cliproto = source / "openvpn/client/cliproto.hpp"
text = cliproto.read_text()
old = """            OPENVPN_LOG_CLIPROTO("TUN recv, size=" << buf.size());"""
new = """            OPENVPN_LOG_CLIPROTO("TUN recv, size=" << buf.size());
            {
                static int logged_cliproto = 0;
                if (logged_cliproto < 10)
                {
                    ++logged_cliproto;
                    OPENVPN_LOG("cliproto recv #" << logged_cliproto << " size=" << buf.size()
                                << " byte0=0x" << std::hex
                                << static_cast<int>(buf.size() ? buf[0] : 0) << std::dec);
                }
            }"""
if old in text and "cliproto recv #" not in text:
    text = text.replace(old, new, 1)
old_send = """                        if (transport->transport_send(buf))
                            proto_context.update_last_sent();
                        else if (halt)
                            return;"""
new_send = """                        const bool sent = transport->transport_send(buf);
                        {
                            static bool logged_send = false;
                            if (!logged_send)
                            {
                                logged_send = true;
                                OPENVPN_LOG("transport_send first=" << sent
                                            << " size=" << buf.size());
                            }
                        }
                        if (sent)
                            proto_context.update_last_sent();
                        else if (halt)
                            return;"""
if old_send in text and "transport_send first=" not in text:
    text = text.replace(old_send, new_send, 1)

old_recv_type = """            ProtoContext::PacketType pt = proto_context.packet_type(buf);"""
new_recv_type = """            ProtoContext::PacketType pt = proto_context.packet_type(buf);
            {
                static int logged_recv_type = 0;
                if (logged_recv_type < 10)
                {
                    ++logged_recv_type;
                    OPENVPN_LOG("transport_recv #" << logged_recv_type << " size=" << buf.size()
                                << " data=" << pt.is_data());
                }
            }"""
if old_recv_type in text and "transport_recv #" not in text:
    text = text.replace(old_recv_type, new_recv_type, 1)

old_recv = """                proto_context.data_decrypt(pt, buf);
                if (buf.size())"""
new_recv = """                proto_context.data_decrypt(pt, buf);
                {
                    static int logged_data = 0;
                    if (logged_data < 10)
                    {
                        ++logged_data;
                        OPENVPN_LOG("data_decrypt #" << logged_data << " size=" << buf.size());
                    }
                }
                if (buf.size())"""
if old_recv in text and "data_decrypt #" not in text:
    text = text.replace(old_recv, new_recv, 1)
old_tun_send = """                        OPENVPN_LOG_CLIPROTO("TUN send, size=" << buf.size());
                        tun->tun_send(buf);"""
new_tun_send = """                        OPENVPN_LOG_CLIPROTO("TUN send, size=" << buf.size());
                        {
                            static int logged_tun_send = 0;
                            if (logged_tun_send < 10)
                            {
                                ++logged_tun_send;
                                OPENVPN_LOG("tun_send #" << logged_tun_send
                                            << " size=" << buf.size());
                            }
                        }
                        tun->tun_send(buf);"""
if old_tun_send in text and "tun_send #" not in text:
    text = text.replace(old_tun_send, new_tun_send, 1)
cliproto.write_text(text)
PY
fi

# MSVC cannot parse a preprocessor conditional inside a macro argument. The
# mbedTLS 2.28-only `mode=` logging branches below trip it; the resulting text
# is identical on GCC/Clang.
python3 - "$O3" <<'PY'
from pathlib import Path
import re
import sys

path = Path(sys.argv[1]) / "openvpn/mbedtls/ssl/sslctx.hpp"
text = path.read_text()
pattern = re.compile(
    r'#if MBEDTLS_VERSION_NUMBER < 0x03000000\s*\n(\s*)<< "mode=" << mode\s*\n\s*#endif'
)
patched, count = pattern.subn(r'\1<< "mode=" << mode', text)
if count:
    path.write_text(patched)
PY

BUILD="$DEPS/build"
mkdir -p "$BUILD"
cmake -S "$CORE_SRC" -B "$BUILD" \
    -DCMAKE_BUILD_TYPE=Release \
    -DOPENVPN3_SOURCE="$O3" \
    -DASIO_INCLUDE_DIR="$DEPS/asio/asio/include" \
    -DMBEDTLS_INCLUDE_DIR="$DEPS/mbedtls-install/include" \
    -DMBEDTLS_LIBRARY="$MBEDTLS_LIB" \
    -DMBEDX509_LIBRARY="$MBEDX509_LIB" \
    -DMBEDCRYPTO_LIBRARY="$MBEDCRYPTO_LIB" \
    -DLZ4_INCLUDE_DIR="$DEPS/lz4/lib" \
    -DLZ4_LIBRARY="$LZ4_LIB"
if [[ -n "$CMAKE_CONFIG_ARG" ]]; then
    cmake --build "$BUILD" --target bamdad-ovpn-core -j "$JOBS" --config "$CMAKE_CONFIG_ARG"
else
    cmake --build "$BUILD" --target bamdad-ovpn-core -j "$JOBS"
fi
CORE_BIN="$(find "$BUILD" -maxdepth 2 -name "bamdad-ovpn-core$EXE" | head -1)"
if [[ -z "$CORE_BIN" ]]; then
    echo "bamdad-ovpn-core build output not found" >&2
    exit 1
fi
cp "$CORE_BIN" "$OUT/bamdad-ovpn-core$EXE"

(
    cd "$GO_SRC"
    go mod tidy
    # Go unit tests cover core protocol helpers and platform counter parsing.
    # Only run when compiling for the host architecture.
    host_goos="$(go env GOHOSTOS)"
    host_goarch="$(go env GOHOSTARCH)"
    if [[ "${GOOS:-$host_goos}" == "$host_goos" && "${GOARCH:-$host_goarch}" == "$host_goarch" ]]; then
        go test ./...
    fi
    CGO_ENABLED=0 go build -trimpath -ldflags="-s -w" -o "$OUT/bamdad-ovpn$EXE" .
)

chmod +x "$OUT/bamdad-ovpn-core$EXE" "$OUT/bamdad-ovpn$EXE"
"$OUT/bamdad-ovpn-core$EXE" --version
ls -lh "$OUT/bamdad-ovpn$EXE" "$OUT/bamdad-ovpn-core$EXE"
