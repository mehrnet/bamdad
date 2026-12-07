#!/usr/bin/env bash
# Report Android native-library page alignment in release APKs.
#
# Android 15 devices can use 16 KiB pages. Every LOAD segment must be aligned
# to at least 0x4000 for those devices (and for Play's 16 KiB requirement).
#
#   scripts/verify-android-16k.sh path/to/app.apk [...]
#
# Exits non-zero when any library is only 4 KiB aligned.
set -euo pipefail

if [ "$#" -eq 0 ]; then
    echo "usage: $0 <apk> [apk ...]" >&2
    exit 2
fi

apks=("$@")
status=0
for apk in "${apks[@]}"; do
    echo "== $apk"
    libs="$(unzip -Z1 "$apk" | grep -E '^lib/.+\.so$' || true)"
    if [ -z "$libs" ]; then
        echo "  no native libraries" >&2
        status=1
        continue
    fi
    while IFS= read -r lib; do
        [ -n "$lib" ] || continue
        tmp="$(mktemp)"
        unzip -p "$apk" "$lib" > "$tmp"
        aligns="$(
            readelf -lW "$tmp" 2>/dev/null \
                | awk '/^[[:space:]]*LOAD/{print $NF}' \
                | sort -u
        )"
        if [ -z "$aligns" ]; then
            echo "  4K?  $lib (no LOAD segments found)"
            status=1
        else
            bad=0
            for align in $aligns; do
                value=$((align))
                if [ "$value" -lt $((0x4000)) ]; then
                    bad=1
                fi
            done
            if [ "$bad" -ne 0 ]; then
                echo "  4K   $lib (align: $(echo "$aligns" | tr '\n' ' '))"
                status=1
            else
                echo "  16K  $lib"
            fi
        fi
        rm -f "$tmp"
    done <<< "$libs"
done

# Android loads uncompressed (stored) .so files directly from the APK when
# extractNativeLibs=false; those zip entries must also be 16 KiB aligned.
# Compressed entries are extracted first and only need the ELF check above.
if ! python3 - "${apks[@]}" <<'PY'
import struct
import sys
import zipfile

bad = False
for apk in sys.argv[1:]:
    with zipfile.ZipFile(apk) as archive, open(apk, "rb") as raw:
        for info in archive.infolist():
            if not info.filename.startswith("lib/") or not info.filename.endswith(".so"):
                continue
            if info.compress_type != zipfile.ZIP_STORED:
                continue
            raw.seek(info.header_offset)
            header = raw.read(30)
            if len(header) != 30:
                print(f"  16K-ZIP-FAIL {info.filename} (short local header)")
                bad = True
                continue
            name_len, extra_len = struct.unpack("<HH", header[26:30])
            data_offset = info.header_offset + 30 + name_len + extra_len
            if data_offset % 16384:
                print(f"  16K-ZIP-FAIL {info.filename} (offset {data_offset})")
                bad = True
            else:
                print(f"  16K-ZIP   {info.filename}")
sys.exit(1 if bad else 0)
PY
then
    status=1
fi

if [ "$status" -ne 0 ]; then
    echo "16 KiB audit failed: rebuild the listed libraries with -Wl,-z,max-page-size=16384, and zipalign stored .so entries to 16 KiB." >&2
fi
exit "$status"
