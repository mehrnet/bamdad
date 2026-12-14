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

adb shell am force-stop com.mehrnet.bamdad
adb shell am start -W -n "$COMPONENT" --ez bamdad_slow_geo true >/dev/null
sleep 3

SIZE=$(adb shell wm size | tr -d '\r' | awk -F' ' '{print $NF}')
W=$(echo "$SIZE" | cut -dx -f1)
H=$(echo "$SIZE" | cut -dx -f2)
echo "screen ${W}x${H}"

# Open Settings while the simulated copy is still running. A frozen main
# thread would ignore this and trigger the system ANR dialog.
adb exec-out screencap -p > "$OUT/before.png"
adb shell input tap $((W * 921 / 1000)) $((H * 66 / 1000))
sleep 3
adb exec-out screencap -p > "$OUT/after.png"

adb shell uiautomator dump /sdcard/window.xml >/dev/null 2>&1 || true
adb pull /sdcard/window.xml "$OUT/window.xml" >/dev/null 2>&1 || true
if grep -qiE "isn't responding|is not responding" "$OUT/window.xml" 2>/dev/null; then
    echo 'anr-dialog-visible'
    cat "$OUT/window.xml"
    exit 1
fi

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
