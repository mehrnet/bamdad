#!/usr/bin/env bash
# Download Android proxy cores and expose them as libbamdad_*.so so Android
# extracts them to nativeLibraryDir.
#
#   scripts/fetch-android-cores.sh <jniLibs-dir> [abi ...]
#
# Xray publishes android-arm64-v8a and android-amd64. sing-box publishes
# android-arm64 and android-amd64 (also arm/386, unused here).
set -euo pipefail

OUT="${1:?usage: fetch-android-cores.sh <jniLibs-dir> [abi ...]}"
shift || true
ABIS=("$@")
if [ "${#ABIS[@]}" -eq 0 ]; then
    ABIS=(arm64-v8a x86_64)
fi

xray_version="${XRAY_VERSION:-latest}"
singbox_version="${SINGBOX_VERSION:-latest}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

ndk="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}"
if [[ -z "$ndk" || ! -d "$ndk" ]]; then
    echo "fetch-android-cores: set ANDROID_NDK_HOME (needed to build sing-box)" >&2
    exit 1
fi
ndk_toolchain="$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin"
ndk_api="${ANDROID_API:-26}"

# Geo data is read by Xray from <data>/assets. The Android app copies these
# packaged assets there on first launch.
main_dir="$(cd "$OUT/.." && pwd)"
assets_out="$main_dir/assets/geo"
mkdir -p "$assets_out"

download() {
    local url="$1" dest="$2"
    echo "Downloading $url"
    curl -fL --retry 5 --retry-all-errors --connect-timeout 20 -o "$dest" "$url"
}

download "https://github.com/v2fly/geoip/releases/latest/download/geoip-only-cn-private.dat" \
    "$tmp/geoip-only-cn-private.dat"

xray_base="https://github.com/XTLS/Xray-core/releases"
if [[ "$xray_version" == "latest" ]]; then
    xray_url_prefix="$xray_base/latest/download"
else
    xray_tag="$xray_version"
    [[ "$xray_tag" == v* ]] || xray_tag="v$xray_tag"
    xray_url_prefix="$xray_base/download/$xray_tag"
fi

singbox_tag="$singbox_version"
if [[ "$singbox_tag" == "latest" ]]; then
    singbox_tag="$(curl -fsSL --retry 3 https://api.github.com/repos/SagerNet/sing-box/releases/latest \
        | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -1)"
    if [[ -z "$singbox_tag" ]]; then
        echo "could not determine the latest sing-box version" >&2
        exit 1
    fi
fi
[[ "$singbox_tag" == v* ]] || singbox_tag="v$singbox_tag"
singbox_ver="${singbox_tag#v}"

singbox_src="$tmp/sing-box-src"
download "https://github.com/SagerNet/sing-box/archive/refs/tags/${singbox_tag}.tar.gz" \
    "$tmp/sing-box-src.tar.gz"
mkdir -p "$singbox_src"
tar -xzf "$tmp/sing-box-src.tar.gz" -C "$singbox_src" --strip-components=1

for abi in "${ABIS[@]}"; do
    mkdir -p "$OUT/$abi"

    case "$abi" in
        arm64-v8a)
            xray_asset="Xray-android-arm64-v8a.zip"
            sb_arch="arm64"
            ;;
        x86_64)
            xray_asset="Xray-android-amd64.zip"
            sb_arch="amd64"
            ;;
        armeabi-v7a)
            # Xray does not publish an arm32 Android binary.
            xray_asset=""
            sb_arch="arm"
            ;;
        *)
            echo "unsupported ABI: $abi" >&2
            exit 1
            ;;
    esac

    if [[ -n "$xray_asset" ]]; then
        xray_zip="$tmp/$abi-xray.zip"
        download "$xray_url_prefix/$xray_asset" "$xray_zip"
        mkdir -p "$tmp/$abi-xray"
        unzip -q -o "$xray_zip" -d "$tmp/$abi-xray"
        cp "$tmp/$abi-xray/xray" "$OUT/$abi/libbamdad_xray.so"
        chmod 755 "$OUT/$abi/libbamdad_xray.so"
        for geo in geosite.dat geoip.dat; do
            if [[ ! -f "$tmp/$abi-xray/$geo" ]]; then
                echo "missing $geo in $xray_asset" >&2
                exit 1
            fi
            cp "$tmp/$abi-xray/$geo" "$assets_out/$geo"
        done
    else
        echo "skipping Xray for $abi (no upstream Android binary)" >&2
    fi

    case "$abi" in
        arm64-v8a)
            goarch="arm64"
            triple="aarch64-linux-android"
            ;;
        x86_64)
            goarch="amd64"
            triple="x86_64-linux-android"
            ;;
        *)
            echo "unsupported ABI for sing-box: $abi" >&2
            exit 1
            ;;
    esac
    cc="$ndk_toolchain/${triple}${ndk_api}-clang"
    cxx="$ndk_toolchain/${triple}${ndk_api}-clang++"
    echo "Building sing-box $singbox_tag for $abi"
    (
        cd "$singbox_src"
        CGO_ENABLED=1 GOOS=android GOARCH="$goarch" \
            CC="$cc" CXX="$cxx" AR="$ndk_toolchain/llvm-ar" \
            go build -trimpath -buildmode=pie \
            -tags "with_gvisor,with_quic,with_dhcp,with_wireguard,with_utls,with_acme,with_clash_api,with_tailscale,with_ccm,with_ocm,with_cloudflared,with_usbip,with_openvpn,with_openconnect,badlinkname,tfogo_checklinkname0" \
            -ldflags "-X runtime.godebugDefault=multipathtcp=0,tlssha1=1 -checklinkname=0 -X github.com/sagernet/sing-box/constant.Version=$singbox_ver -s -w -extldflags=-Wl,-z,max-page-size=16384" \
            -o "$OUT/$abi/libbamdad_singbox.so" ./cmd/sing-box
    )
    chmod 755 "$OUT/$abi/libbamdad_singbox.so"
done

cp "$tmp/geoip-only-cn-private.dat" "$assets_out/geoip-only-cn-private.dat"
echo "Android cores installed under $OUT"
echo "Android geo assets installed under $assets_out"
