#!/usr/bin/env bash
# Emulator UI smoke for the import menu, manual profile dialog, QR scanner and
# split-tunneling picker. Coordinates are derived from the 1080x1920 Pixel 2
# profile used by the workflow; the app has no exposed accessibility tree, so
# the Slint surfaces are reached by tap coordinates. Native dialogs (the app
# picker, the document picker, the QR scanner) do expose a UiAutomator tree.
set -euo pipefail

OUT=/tmp/bamdad-ui-smoke
rm -rf "$OUT"
mkdir -p "$OUT"

APK=$(find /home/runner/work -type f -name 'app-debug.apk' -print -quit)
test -f "$APK"

launcher_component() {
    adb shell cmd package resolve-activity --brief \
        -a android.intent.action.MAIN \
        -c android.intent.category.LAUNCHER com.mehrnet.bamdad 2>/dev/null \
        | tr -d '\r' | tail -1
}

dump_ui() {
    adb shell uiautomator dump /sdcard/window.xml >/dev/null 2>&1 || true
    adb pull /sdcard/window.xml "$OUT/$1.xml" >/dev/null 2>&1 || true
}

node_center() {
    # node_center XML TEXT|CLASS -> "x y" or nothing
    python3 - "$1" "$2" <<'PY'
import re
import sys
import xml.etree.ElementTree as ET

path, needle = sys.argv[1], sys.argv[2]
try:
    root = ET.parse(path).getroot()
except Exception:
    sys.exit(0)
for node in root.iter("node"):
    text = (node.get("text") or "").strip()
    cls = (node.get("class") or "").strip()
    if needle.startswith("class="):
        if cls != needle[6:]:
            continue
    elif text.lower() != needle.lower():
        continue
    match = re.match(r"\[(\d+),(\d+)\]\[(\d+),(\d+)\]", node.get("bounds") or "")
    if not match:
        continue
    x1, y1, x2, y2 = map(int, match.groups())
    print((x1 + x2) // 2, (y1 + y2) // 2)
    break
PY
}

package_center() {
    # First package-looking TextView in the native app picker.
    python3 - "$1" <<'PY'
import re
import sys
import xml.etree.ElementTree as ET

try:
    root = ET.parse(sys.argv[1]).getroot()
except Exception:
    sys.exit(0)
for node in root.iter("node"):
    text = (node.get("text") or "").strip()
    if "." not in text or " " in text:
        continue
    if text in {"com.mehrnet.bamdad"}:
        continue
    if not re.fullmatch(r"[A-Za-z0-9_.]+", text):
        continue
    match = re.match(r"\[(\d+),(\d+)\]\[(\d+),(\d+)\]", node.get("bounds") or "")
    if not match:
        continue
    x1, y1, x2, y2 = map(int, match.groups())
    print((x1 + x2) // 2, (y1 + y2) // 2)
    break
PY
}

adb install -r "$APK"
adb shell pm grant com.mehrnet.bamdad android.permission.POST_NOTIFICATIONS || true
adb shell pm grant com.mehrnet.bamdad android.permission.CAMERA || true
adb shell settings put global hide_error_dialogs 1 || true
adb shell settings put global anr_show_background 0 || true
adb shell am broadcast -a android.intent.action.CLOSE_SYSTEM_DIALOGS || true
adb logcat -c

COMPONENT=$(launcher_component)
test -n "$COMPONENT"
adb shell am start -W -n "$COMPONENT" >/dev/null
sleep 5

SIZE=$(adb shell wm size | tr -d '\r' | awk -F' ' '{print $NF}')
W=$(echo "$SIZE" | cut -dx -f1)
H=$(echo "$SIZE" | cut -dx -f2)
echo "screen ${W}x${H}"
tap_ratio() {
    adb shell input tap $((W * $1 / 1000)) $((H * $2 / 1000))
}

relaunch() {
    adb shell am force-stop com.mehrnet.bamdad
    adb shell am start -W -n "$COMPONENT" >/dev/null
    sleep 5
}

broadcast_validate_split() {
    # adb shell re-parses the command string remotely, so the JSON payload
    # needs its own shell quoting on top of local argument quoting.
    adb shell "am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
        --es validateSplit '$1'" >/dev/null
}

echo '--- split-tunnel option validation ---'
adb logcat -c
broadcast_validate_split '{"split_mode":"allow","split_apps":["com.mehrnet.bamdad"]}'
for _ in $(seq 1 30); do
    adb logcat -d -s BamdadNativeProbe:I '*:S' | grep -q 'split-options-rejected' && break
    sleep 0.2
done
if ! adb logcat -d -s BamdadNativeProbe:I '*:S' | grep -q 'split-options-rejected allow-only split tunneling requires at least one selected app'; then
    echo 'allow-only-empty-not-rejected'
    adb logcat -d -s BamdadNativeProbe:I '*:S' || true
    exit 1
fi
adb logcat -c
broadcast_validate_split '{"split_mode":"allow","split_apps":["com.example.app"]}'
for _ in $(seq 1 30); do
    adb logcat -d -s BamdadNativeProbe:I '*:S' | grep -q 'split-options-ok' && break
    sleep 0.2
done
if ! adb logcat -d -s BamdadNativeProbe:I '*:S' | grep -q 'split-options-ok'; then
    echo 'allow-only-valid-app-rejected'
    adb logcat -d -s BamdadNativeProbe:I '*:S' || true
    exit 1
fi
broadcast_validate_split '{"split_mode":"off"}'
adb logcat -c
adb shell "am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver --ez validateCapture true" >/dev/null
for _ in $(seq 1 30); do
    adb logcat -d -s BamdadNativeProbe:I '*:S' | grep -q 'capture-default-ok' && break
    sleep 0.2
done
if ! adb logcat -d -s BamdadNativeProbe:I '*:S' | grep -q 'capture-default-ok'; then
    echo 'split-default-route-capture-not-detected'
    adb logcat -d -s BamdadNativeProbe:I '*:S' || true
    exit 1
fi
echo 'split-options-validation-ok'

echo '--- settings page ---'
tap_ratio 921 66
sleep 2
adb exec-out screencap -p > "$OUT/settings-top.png"
# Bring the split-tunneling / Allow LAN rows into view. A slow swipe avoids
# the kinetic-scroll variance that depends on the current content height.
adb shell input swipe $((W / 2)) $((H * 80 / 100)) $((W / 2)) $((H * 55 / 100)) 800
sleep 1
adb exec-out screencap -p > "$OUT/settings-scrolled.png"
# The country bypass rows sit above split tunneling; scroll further so the
# picker row is inside the tap range below.
adb shell input swipe $((W / 2)) $((H * 85 / 100)) $((W / 2)) $((H * 50 / 100)) 800
sleep 1
adb exec-out screencap -p > "$OUT/settings-scrolled-further.png"
# Cache endpoint DNS and bypass-country controls were added above split
# tunneling, so one more page is needed to bring the picker row into view.
adb shell input swipe $((W / 2)) $((H * 85 / 100)) $((W / 2)) $((H * 50 / 100)) 800
sleep 1
adb exec-out screencap -p > "$OUT/settings-scrolled-split.png"

echo '--- split apps picker ---'
opened=false
for y in 250 300 350 400 450 500 550 600 650 700 750 800 850 900; do
    tap_ratio 794 "$y"
    sleep 0.7
    dump_ui picker
    if grep -q 'Split tunneling' "$OUT/picker.xml" 2>/dev/null; then
        opened=true
        break
    fi
done
if $opened; then
    echo 'split-apps-picker-open'
    adb exec-out screencap -p > "$OUT/split-picker.png"
    # Select every app so the Settings strip has to render the "+N" tile.
    SELECT_ALL=$(node_center "$OUT/picker.xml" "Select all")
    if [ -z "$SELECT_ALL" ]; then
        echo 'no-select-all'
        exit 1
    fi
    adb shell input tap $SELECT_ALL
    sleep 0.5
    SAVE=$(node_center "$OUT/picker.xml" "Save")
    if [ -z "$SAVE" ]; then
        echo 'no-save-button'
        exit 1
    fi
    adb shell input tap $SAVE
    sleep 2
    adb logcat -d -v threadtime > "$OUT/split-logcat.txt"
    if grep -q 'split tunneling: [0-9][0-9]* app' "$OUT/split-logcat.txt" &&
        grep -q 'split apps metadata: [1-9][0-9]* entries' "$OUT/split-logcat.txt"; then
        echo 'split-apps-ok'
    else
        echo 'split-apps-not-persisted'
        exit 1
    fi
else
    echo 'split-apps-picker-not-found'
    exit 1
fi
adb exec-out screencap -p > "$OUT/split-apps-after.png"

echo '--- import menu: file / QR / manual ---'
# Start each flow from a clean activity so a menu left open by the previous
# step cannot swallow the next tap.
relaunch
tap_ratio 796 66
sleep 1
adb exec-out screencap -p > "$OUT/menu.png"

# Add from file or zip → Android document picker.
tap_ratio 420 152
sleep 2
adb shell dumpsys activity activities 2>/dev/null | grep -E 'ResumedActivity|mResumedActivity' \
    > "$OUT/file-activity.txt" || true
if grep -q 'DocumentsActivity\|documentsui' "$OUT/file-activity.txt"; then
    echo 'file-picker-ok'
else
    echo 'file-picker-missing'
    cat "$OUT/file-activity.txt" || true
    exit 1
fi
adb shell input keyevent 4
sleep 1
relaunch

# Add from QR code → embedded ZXing CaptureActivity.
tap_ratio 796 66
sleep 1
tap_ratio 420 214
sleep 3
adb logcat -d -v threadtime > "$OUT/qr-logcat.txt"
adb shell dumpsys activity activities 2>/dev/null | grep -E 'ResumedActivity|mResumedActivity' \
    > "$OUT/qr-activity.txt" || true
if grep -q 'CaptureActivity' "$OUT/qr-activity.txt"; then
    echo 'qr-scanner-ok'
else
    echo 'qr-scanner-missing'
    cat "$OUT/qr-activity.txt" || true
    exit 1
fi
adb exec-out screencap -p > "$OUT/qr-scanner.png"
adb shell input keyevent 4
sleep 1
relaunch

# Create manually → Slint form.
tap_ratio 796 66
sleep 1
tap_ratio 420 400
sleep 2
adb exec-out screencap -p > "$OUT/manual-form.png"
echo 'manual-form-captured'

echo 'ui-smoke-ok'
