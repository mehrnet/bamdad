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

status=0
for apk in "$@"; do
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

if [ "$status" -ne 0 ]; then
    echo "16 KiB audit failed: rebuild the listed libraries with -Wl,-z,max-page-size=16384." >&2
fi
exit "$status"
