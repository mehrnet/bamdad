#!/usr/bin/env bash
# Startup ANR regression smoke.
#
# The debug APK can simulate a 20 s geo-asset copy. The copy runs on a
# background thread; the app must stay responsive enough that Android never
# raises "Bamdad isn't responding". Before the fix the copy ran in
# onCreate before super.onCreate and blocked the main thread.
set -euo pipefail

OUT=/tmp/bamdad-anr-smoke
rm -rf "$OUT"
mkdir -p "$OUT"

APK=$(find /home/runner/work -type f -name 'app-debug.apk' -print -quit)
test -f "$APK"
adb install -r "$APK"
adb shell pm grant com.mehrnet.bamdad android.permission.POST_NOTIFICATIONS || true
adb shell settings put global anr_show_background 1 || true
adb shell settings put global hide_error_dialogs 0 || true
adb logcat -c

# Start MainActivity directly: the launcher alias (LauncherCyan etc.) does
# not forward the debug extra to the activity.
COMPONENT=com.mehrnet.bamdad/.MainActivity

# Prints a tab-separated description when an ANR dialog is on screen:
#   BAMDAD <title> (exit 2) or OTHER <title> [wait-x wait-y] (exit 0).
# Only Bamdad's own ANR is a regression; the API 36 launcher (Quickstep) can
# raise its own ANR during a slow emulator boot.
inspect_anr_dialog() {
    python3 - "$1" <<'PY'
import re
import sys
import xml.etree.ElementTree as ET

try:
    root = ET.parse(sys.argv[1]).getroot()
except Exception:
    sys.exit(0)
title = None
wait = None
for node in root.iter("node"):
    resource = (node.get("resource-id") or "").strip()
    text = (node.get("text") or "").strip()
    if resource == "android:id/alertTitle":
        title = text
    if text == "Wait":
        match = re.match(r"\[(\d+),(\d+)\]\[(\d+),(\d+)\]", node.get("bounds") or "")
        if match:
            x1, y1, x2, y2 = map(int, match.groups())
            wait = ((x1 + x2) // 2, (y1 + y2) // 2)
if not title or not re.search(r"isn't responding|is not responding", title, re.I):
    sys.exit(0)
if "bamdad" in title.lower() or "com.mehrnet.bamdad" in title.lower():
    print("BAMDAD\t" + title)
    sys.exit(2)
line = "OTHER\t" + title
if wait:
    line += "\t{}\t{}".format(*wait)
print(line)
PY
}

check_anr_dialog() {
    local name="$1"
    adb shell uiautomator dump /sdcard/window.xml >/dev/null 2>&1 || true
    adb pull /sdcard/window.xml "$OUT/$name.xml" >/dev/null 2>&1 || true
    local result status
    set +e
    result=$(inspect_anr_dialog "$OUT/$name.xml")
    status=$?
    set -e
    if [ "$status" -eq 2 ]; then
        echo 'anr-dialog-visible'
        cat "$OUT/$name.xml"
        exit 1
    fi
    if [ -n "$result" ]; then
        echo "unrelated-anr-dialog: $result"
        if [[ "$result" == OTHER* ]]; then
            local parts=()
            IFS=$'\t' read -r -a parts <<<"$result"
            if [ "${#parts[@]}" -ge 4 ]; then
                adb shell input tap "${parts[2]}" "${parts[3]}"
                sleep 1
            fi
        fi
    fi
}

adb shell am force-stop com.mehrnet.bamdad
adb shell am start -W -n "$COMPONENT" --ez bamdad_slow_geo true >/dev/null
sleep 3
check_anr_dialog startup

SIZE=$(adb shell wm size | tr -d '\r' | awk -F' ' '{print $NF}')
W=$(echo "$SIZE" | cut -dx -f1)
H=$(echo "$SIZE" | cut -dx -f2)
echo "screen ${W}x${H}"

# Open Settings while the simulated copy is still running. A frozen main
# thread would ignore this and trigger the system ANR dialog.
adb exec-out screencap -p > "$OUT/before.png"
adb shell input tap $((W * 921 / 1000)) $((H * 66 / 1000))
sleep 3
check_anr_dialog after-settings
adb exec-out screencap -p > "$OUT/after.png"

adb logcat -d -v threadtime > "$OUT/logcat.txt"
if ! grep -q 'simulating a slow geo asset copy' "$OUT/logcat.txt"; then
    echo 'slow-geo-hook-not-active'
    grep -E 'Bamdad|geo' "$OUT/logcat.txt" | tail -20
    exit 1
fi
if grep -Eq 'ANR in com\.mehrnet\.bamdad|am_anr.*com\.mehrnet\.bamdad' "$OUT/logcat.txt"; then
    echo 'anr-in-logcat'
    grep -E 'ANR in com\.mehrnet\.bamdad|am_anr.*com\.mehrnet\.bamdad' "$OUT/logcat.txt"
    exit 1
fi

adb shell dumpsys activity lastanr > "$OUT/lastanr.txt" 2>/dev/null || true
if grep -q 'com.mehrnet.bamdad' "$OUT/lastanr.txt" 2>/dev/null; then
    echo 'lastanr-mentions-bamdad'
    cat "$OUT/lastanr.txt"
    exit 1
fi

# Let the simulated 20 s copy finish; the process must still be healthy and
# responsive afterwards.
sleep 20
adb shell pidof com.mehrnet.bamdad > "$OUT/pid.txt"
test -s "$OUT/pid.txt"
adb logcat -d -v threadtime > "$OUT/logcat-final.txt"
if grep -Eq 'ANR in com\.mehrnet\.bamdad|am_anr.*com\.mehrnet\.bamdad' "$OUT/logcat-final.txt"; then
    echo 'anr-after-copy'
    grep -E 'ANR in com\.mehrnet\.bamdad|am_anr.*com\.mehrnet\.bamdad' "$OUT/logcat-final.txt"
    exit 1
fi
adb exec-out screencap -p > "$OUT/final.png"

echo 'android-anr-smoke-ok'
