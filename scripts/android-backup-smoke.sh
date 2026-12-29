#!/usr/bin/env bash
# Android emulator smoke for full-store backup import. It exercises the real
# Rust/JNI import path with a sanitized 457-profile ~1.5 MB backup, confirms
# the Slint warning, checks the persisted store, verifies the file is listed
# by the native document picker, and drives the same file URI through
# MainActivity.onActivityResult's production result path.
set -euo pipefail

OUT=/tmp/bamdad-backup-smoke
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

adb install -r "$APK"
adb shell pm grant com.mehrnet.bamdad android.permission.POST_NOTIFICATIONS >/dev/null 2>&1 || true
adb shell settings put global hide_error_dialogs 1 || true
adb shell settings put global anr_show_background 0 || true
adb shell am broadcast -a android.intent.action.CLOSE_SYSTEM_DIALOGS || true

FIXTURE="$OUT/bamdad-backup-smoke.json"
python3 scripts/write-backup-smoke-fixture.py "$FIXTURE"
adb shell "run-as com.mehrnet.bamdad sh -c 'mkdir -p files && cat > files/bamdad-backup-smoke.json'" < "$FIXTURE"
adb push "$FIXTURE" /sdcard/Download/bamdad-backup-smoke.json >/dev/null
adb shell chmod 644 /sdcard/Download/bamdad-backup-smoke.json || true
adb shell am broadcast \
    -a android.intent.action.MEDIA_SCANNER_SCAN_FILE \
    -d file:///sdcard/Download/bamdad-backup-smoke.json >/dev/null 2>&1 || true
adb shell content call --uri content://media --method scan_file \
    --arg /sdcard/Download/bamdad-backup-smoke.json >/dev/null 2>&1 || true

COMPONENT=$(launcher_component)
test -n "$COMPONENT"
adb logcat -c
adb shell am start -W -n "$COMPONENT" >/dev/null
ready=false
for _ in $(seq 1 240); do
    if adb logcat -d -v brief | grep -q 'UI attached (Bamdad'; then
        ready=true
        break
    fi
    sleep 0.5
done
adb logcat -d -v time > "$OUT/startup-logcat.txt" || true
if ! $ready; then
    echo 'app-ui-not-ready'
    cat "$OUT/startup-logcat.txt" || true
    exit 1
fi

echo '--- direct backup import (read + JNI + parse + confirm + save) ---'
adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --es importBackupPath /data/user/0/com.mehrnet.bamdad/files/bamdad-backup-smoke.json >/dev/null
for _ in $(seq 1 150); do
    if adb logcat -d -v brief | grep -q 'backup import: opening confirmation'; then
        break
    fi
    sleep 0.2
done
adb logcat -d -v time > "$OUT/direct-import-logcat.txt"
adb exec-out screencap -p > "$OUT/backup-warning.png"
if ! grep -q 'backup import: parsed 457 profiles, 4 subscriptions' "$OUT/direct-import-logcat.txt"; then
    echo 'backup-direct-parse-failed'
    cat "$OUT/direct-import-logcat.txt" || true
    exit 1
fi

adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --ez confirmBackupWarning true >/dev/null
for _ in $(seq 1 100); do
    if adb logcat -d -v brief | grep -q 'backup import: applied'; then
        break
    fi
    sleep 0.2
done
adb logcat -d -v time > "$OUT/confirm-import-logcat.txt"
if ! grep -q 'backup import: applied and queued save' "$OUT/confirm-import-logcat.txt"; then
    echo 'backup-direct-apply-failed'
    cat "$OUT/confirm-import-logcat.txt" || true
    exit 1
fi

sleep 2
STORE=""
for candidate in files/profiles.json profiles.json; do
    if adb shell run-as com.mehrnet.bamdad test -f "$candidate"; then
        STORE=$candidate
        break
    fi
done
if [ -z "$STORE" ]; then
    STORE=$(adb shell run-as com.mehrnet.bamdad find . -name profiles.json -print \
        | tr -d '\r' | head -1)
fi
if [ -z "$STORE" ]; then
    echo 'backup-store-file-missing'
    adb shell run-as com.mehrnet.bamdad ls -la . files 2>&1 || true
    exit 1
fi
adb exec-out run-as com.mehrnet.bamdad cat "$STORE" > "$OUT/profiles.json"
python3 - "$OUT/profiles.json" <<'PY'
import json
import pathlib
import sys

path = pathlib.Path(sys.argv[1])
store = json.loads(path.read_text())
assert len(store["profiles"]) == 457, len(store["profiles"])
assert len(store["subscriptions"]) == 4, len(store["subscriptions"])
assert store["selected_id"] == "p-ovpn-0", store.get("selected_id")
assert store["settings"]["theme"] == "black", store["settings"].get("theme")
print("backup-direct-import-ok")
PY

picker_file_visible() {
    python3 - "$1" > "$OUT/backup-picker.txt" <<'PY'
import pathlib
import sys
import xml.etree.ElementTree as ET

path = pathlib.Path(sys.argv[1])
if not path.exists() or path.stat().st_size == 0:
    print("backup-picker-ui-missing")
    raise SystemExit(1)
root = ET.parse(path).getroot()
texts = []
for node in root.iter("node"):
    text = (node.get("text") or "").strip()
    if text:
        texts.append(text)
print("picker-texts:", " | ".join(texts[:40]))
if not any("bamdad-backup-smoke.json" in text for text in texts):
    raise SystemExit(1)
PY
}

echo '--- document picker sees the JSON backup and the result path imports it ---'
adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --ez openBackupPicker true >/dev/null
picker_visible=false
for _ in $(seq 1 20); do
    sleep 1
    dump_ui backup-picker
    if picker_file_visible "$OUT/backup-picker.xml"; then
        picker_visible=true
        break
    fi
done
adb shell dumpsys activity activities 2>/dev/null \
    | grep -E 'ResumedActivity|mResumedActivity' > "$OUT/backup-picker-activity.txt" || true
if ! grep -q 'com.android.documentsui' "$OUT/backup-picker-activity.txt"; then
    echo 'backup-picker-not-open'
    cat "$OUT/backup-picker-activity.txt" || true
    exit 1
fi
if ! $picker_visible; then
    cat "$OUT/backup-picker.txt" || true
    echo 'backup-picker-file-not-visible'
    exit 1
fi
cat "$OUT/backup-picker.txt"
echo 'backup-picker-file-visible-ok'
adb exec-out screencap -p > "$OUT/backup-picker.png"
adb shell input keyevent 4
for _ in $(seq 1 30); do
    if adb shell dumpsys activity activities 2>/dev/null | grep -q 'com.mehrnet.bamdad/.MainActivity'; then
        break
    fi
    sleep 0.3
done

# Deliver the same file through MainActivity.onActivityResult (the activity
# result branch used by the document picker), including its off-thread reader
# and the transition into Slint's event loop.
adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --es importBackupUri file:///data/user/0/com.mehrnet.bamdad/files/bamdad-backup-smoke.json >/dev/null
for _ in $(seq 1 150); do
    if adb logcat -d -v brief | grep -q 'backup import: opening confirmation'; then
        break
    fi
    sleep 0.2
done
adb logcat -d -v time > "$OUT/picker-import-logcat.txt"
adb exec-out screencap -p > "$OUT/picker-warning.png"
if ! grep -q 'backup import picker result=-1 hasData=true' "$OUT/picker-import-logcat.txt" ||
    ! grep -Eq 'backup import: read [0-9]+ chars' "$OUT/picker-import-logcat.txt" ||
    ! grep -q 'backup import: parsed 457 profiles, 4 subscriptions' "$OUT/picker-import-logcat.txt"; then
    echo 'backup-picker-import-failed'
    cat "$OUT/picker-import-logcat.txt" || true
    exit 1
fi

adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --ez confirmBackupWarning true >/dev/null
for _ in $(seq 1 100); do
    if adb logcat -d -v brief | grep -q 'backup import: applied'; then
        break
    fi
    sleep 0.2
done
adb logcat -d -v time > "$OUT/picker-confirm-logcat.txt"
if ! grep -q 'backup import: applied and queued save' "$OUT/picker-confirm-logcat.txt"; then
    echo 'backup-picker-confirm-failed'
    cat "$OUT/picker-confirm-logcat.txt" || true
    exit 1
fi

sleep 2
adb exec-out run-as com.mehrnet.bamdad cat "$STORE" > "$OUT/profiles-picker.json"
python3 - "$OUT/profiles-picker.json" <<'PY'
import json
import pathlib
import sys

store = json.loads(pathlib.Path(sys.argv[1]).read_text())
assert len(store["profiles"]) == 457, len(store["profiles"])
assert store["selected_id"] == "p-ovpn-0", store.get("selected_id")
print("backup-picker-import-ok")
PY

echo 'backup-smoke-ok'
