#!/usr/bin/env bash
# Android e2e matrix: connect each seeded proxy profile through the real app,
# verify tun0 + HTTP traffic + the VPN notification, then disconnect.
#
#   APK=... PROFILES_JSON=... NETCHECK=... scripts/android-protocol-matrix.sh
set -euo pipefail

OUT=/tmp/bamdad-protocol-matrix
rm -rf "$OUT"
mkdir -p "$OUT"

APK="${APK:?set APK to the debug APK}"
PROFILES_JSON="${PROFILES_JSON:?set PROFILES_JSON to the generated store}"
NETCHECK="${NETCHECK:-}"
CONSENT="$(dirname "$0")/android-consent.py"
DATA_DIR=/data/user/0/com.mehrnet.bamdad/files
IDS=(xray-vless xray-vmess xray-trojan xray-shadowsocks \
    singbox-vless singbox-vmess singbox-trojan singbox-shadowsocks)

adb install -r "$APK"
adb shell pm grant com.mehrnet.bamdad android.permission.POST_NOTIFICATIONS || true
adb shell settings put global hide_error_dialogs 1 || true
adb shell settings put global anr_show_background 0 || true

launcher_component() {
    adb shell cmd package resolve-activity --brief \
        -a android.intent.action.MAIN \
        -c android.intent.category.LAUNCHER com.mehrnet.bamdad 2>/dev/null \
        | tr -d '\r' | tail -1
}

launch_app() {
    local component
    component=$(launcher_component)
    test -n "$component"
    adb shell am start -W -n "$component" >/dev/null
}

launch_app >/dev/null 2>&1 || true
sleep 3
adb shell am force-stop com.mehrnet.bamdad || true
adb shell run-as com.mehrnet.bamdad mkdir -p "$DATA_DIR"
adb shell "run-as com.mehrnet.bamdad sh -c 'cat > $DATA_DIR/profiles.json'" < "$PROFILES_JSON"
adb logcat -c
launch_app >/dev/null
sleep 3

if [[ -n "$NETCHECK" ]]; then
    adb push "$NETCHECK" /data/local/tmp/bamdad-netcheck >/dev/null
    adb shell chmod 755 /data/local/tmp/bamdad-netcheck
fi

accept_consent() {
    for _ in $(seq 1 10); do
        adb shell uiautomator dump /sdcard/window.xml >/dev/null 2>&1 || true
        adb pull /sdcard/window.xml "$OUT/window.xml" >/dev/null 2>&1 || true
        if python3 "$CONSENT" "$OUT/window.xml" | tee "$OUT/consent.txt" | grep -q 'tapping'; then
            return 0
        fi
        if ! grep -q 'com.android.vpndialogs' "$OUT/window.xml" 2>/dev/null; then
            return 0
        fi
        sleep 2
    done
    return 1
}

wait_tun() {
    for _ in $(seq 1 40); do
        if adb shell ip addr show tun0 2>/dev/null | grep -q 'inet '; then
            return 0
        fi
        sleep 1
    done
    return 1
}

wait_no_tun() {
    for _ in $(seq 1 30); do
        if ! adb shell ip addr show tun0 2>/dev/null | grep -q 'inet '; then
            return 0
        fi
        sleep 1
    done
    return 1
}

run_netcheck() {
    [[ -n "$NETCHECK" ]] || return 0
    for _ in $(seq 1 4); do
        if adb shell /data/local/tmp/bamdad-netcheck example.com 80 \
            > "$OUT/netcheck.txt" 2>&1 && grep -q 'HTTP/1' "$OUT/netcheck.txt"; then
            return 0
        fi
        sleep 3
    done
    return 1
}

first=true
for id in "${IDS[@]}"; do
    connected=false
    connected_before=$(adb logcat -d -v threadtime 2>/dev/null | grep -c 'to=connected' || true)
    for attempt in 1 2 3; do
        adb shell am broadcast -a com.mehrnet.bamdad.E2E_CONNECT \
            --es action connect --es id "$id" >/dev/null
        if $first; then
            accept_consent || true
            first=false
        fi
        if wait_tun; then
            connected=true
            break
        fi
        echo "android-matrix-$id-attempt-$attempt-no-tun" >&2
        adb shell am broadcast -a com.mehrnet.bamdad.E2E_CONNECT \
            --es action disconnect >/dev/null
        wait_no_tun || true
        sleep 2
    done
    if ! $connected; then
        echo "android-matrix-$id-no-tun" >&2
        adb logcat -d -v threadtime > "$OUT/logcat-$id.txt" || true
        exit 1
    fi
    ui_connected=false
    for _ in $(seq 1 12); do
        connected_now=$(adb logcat -d -v threadtime 2>/dev/null | grep -c 'to=connected' || true)
        if [ "${connected_now:-0}" -gt "${connected_before:-0}" ]; then
            ui_connected=true
            break
        fi
        sleep 1
    done
    if ! $ui_connected; then
        echo "android-matrix-$id-ui-stuck-connecting" >&2
        adb logcat -d -v threadtime > "$OUT/logcat-$id.txt" || true
        grep -Ei 'transition:|BamdadVpn|BamdadTunnel|proxy check' "$OUT/logcat-$id.txt" | tail -120 || true
        exit 1
    fi
    if ! run_netcheck; then
        echo "android-matrix-$id-no-traffic" >&2
        cat "$OUT/netcheck.txt" 2>/dev/null || true
        adb logcat -d -v threadtime > "$OUT/logcat-$id.txt" || true
        exit 1
    fi
    adb exec-out screencap -p > "$OUT/$id.png"
    if adb shell dumpsys notification --noredact 2>/dev/null | grep -q 'com.mehrnet.bamdad'; then
        echo "android-matrix-$id-notification-ok"
    else
        echo "android-matrix-$id-notification-missing" >&2
        exit 1
    fi
    echo "android-matrix-$id-ok"

    adb shell am broadcast -a com.mehrnet.bamdad.E2E_CONNECT \
        --es action disconnect >/dev/null
    if ! wait_no_tun; then
        echo "android-matrix-$id-disconnect-failed" >&2
        adb logcat -d -v threadtime > "$OUT/logcat-$id.txt" || true
        exit 1
    fi
    sleep 2
done

adb logcat -d -v threadtime > "$OUT/full-logcat.txt"
! grep -q 'FATAL EXCEPTION' "$OUT/full-logcat.txt"
grep -q 'hev tunnel started' "$OUT/full-logcat.txt" || {
    echo 'android-matrix-hev-forwarder-missing' >&2
    exit 1
}
echo "android-matrix-ok"
