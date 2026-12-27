#!/usr/bin/env bash
# Android smoke test for the native WireGuard/AmneziaWG backend.
# Starts the GoBackend from a seeded .conf and verifies the VpnService TUN.
set -euo pipefail

OUT=/tmp/bamdad-wg-smoke
rm -rf "$OUT"
mkdir -p "$OUT"

. "$(dirname "$0")/android-check-tunnel-options.sh"

APK=$(find /home/runner/work -type f -name 'app-debug.apk' -print -quit)
test -f "$APK"
installed=false
for _ in 1 2 3; do
    if adb install -r "$APK"; then
        installed=true
        break
    fi
    sleep 5
done
if ! $installed; then
    echo 'apk-install-failed'
    exit 1
fi

# The 16 KB job sets this to prove the image really uses 16 KB pages; the
# normal 4 KB smoke leaves it unset.
if [ -n "${BAMDAD_EXPECT_PAGE_SIZE:-}" ]; then
    PAGE_SIZE=$(adb shell getconf PAGE_SIZE | tr -d '\r')
    if [ "$PAGE_SIZE" != "$BAMDAD_EXPECT_PAGE_SIZE" ]; then
        echo "page-size-mismatch: $PAGE_SIZE"
        exit 1
    fi
    echo "page-size-ok: $PAGE_SIZE"
fi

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
    adb shell am start -W -n "$component"
}

# Create the data dir first, then seed a native WireGuard profile.
launch_app >/dev/null 2>&1 || true
sleep 3
adb shell am force-stop com.mehrnet.bamdad || true
DATA_DIR=/data/user/0/com.mehrnet.bamdad/files
adb shell run-as com.mehrnet.bamdad mkdir -p "$DATA_DIR"
WG_CLIENT=${BAMDAD_WG_CLIENT_CONF:-/tmp/bamdad-wg/client.conf}
if [ -f "$WG_CLIENT" ]; then
    python3 - "$WG_CLIENT" > "$OUT/profiles.json" <<'PY'
import json, sys
conf = open(sys.argv[1]).read()
store = {
    "settings": {
        "socks_port": 10808,
        "http_port": 10809,
        "system_proxy": False,
        "api_addr": "127.0.0.1",
        "accent": "pink",
        "theme": "dark",
        "custom_dns": "9.9.9.9",
        "bypass_cidrs": "203.0.113.0/24",
        "bypass_countries": ["IR"],
    },
    "profiles": [{
        "id": "wg-test",
        "name": "Test \u00b7 WireGuard",
        "core": "sing-box",
        "transport": "wireguard",
        "protocol": "wireguard",
        "address": "10.0.2.2",
        "port": 51820,
        "raw_config": conf,
        "source": None,
    }],
    "selected": "Test \u00b7 WireGuard",
    "selected_id": "wg-test",
    "default_group_name": "Default",
    "group_order": {},
}
print(json.dumps(store))
PY
else
    cp scripts/android-test-wireguard.json "$OUT/profiles.json"
fi
PROBE_CONF="$OUT/probe.conf"
if [ -f "$WG_CLIENT" ]; then
    cp "$WG_CLIENT" "$PROBE_CONF"
else
    python3 - "$PROBE_CONF" <<'PY'
import json, sys
store = json.load(open("scripts/android-test-wireguard.json"))
open(sys.argv[1], "w").write(store["profiles"][0]["raw_config"])
PY
fi
adb shell "run-as com.mehrnet.bamdad sh -c 'cat > $DATA_DIR/profiles.json'" \
    < "$OUT/profiles.json"
adb push "$PROBE_CONF" /data/local/tmp/bamdad-probe.conf >/dev/null
adb shell run-as com.mehrnet.bamdad cp /data/local/tmp/bamdad-probe.conf "$DATA_DIR/probe.conf"
adb shell pm grant com.mehrnet.bamdad android.permission.POST_NOTIFICATIONS || true
adb shell settings put global hide_error_dialogs 1 || true
adb shell am broadcast -a android.intent.action.CLOSE_SYSTEM_DIALOGS || true
adb logcat -c

launch_app
sleep 8
adb exec-out screencap -p > "$OUT/before.png"

# Exercise the userspace WireGuard probe before connecting: it must run the
# real config, expose a loopback SOCKS listener, and carry an HTTPS HEAD
# without taking the VpnService slot.
adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --es path "$DATA_DIR/probe.conf" >/dev/null
PROBE_LOG=""
for _ in $(seq 1 15); do
    PROBE_LOG=$(adb logcat -d -s BamdadNativeProbe:I '*:S' | tr -d '\r')
    if echo "$PROBE_LOG" | grep -q 'native-probe-ok'; then
        echo "$PROBE_LOG" | tail -1
        break
    fi
    if echo "$PROBE_LOG" | grep -q 'native-probe-failed'; then
        echo "$PROBE_LOG" | tail -1
        echo 'native-probe-failed'
        exit 1
    fi
    sleep 2
done
if ! echo "$PROBE_LOG" | grep -q 'native-probe-ok'; then
    echo 'native-probe-timeout'
    adb logcat -d | grep -Ei 'BamdadNativeProbe|BamdadAmnezia|GoBackend' | tail -40 || true
    exit 1
fi

# The 16 KB page-size image is userdebug and its Play Services process crashes
# independently of Bamdad. The userspace probe already proves the app installed,
# launched, loaded every native library, and carried traffic on 16 KB pages.
if [ "${BAMDAD_PROBE_ONLY:-}" = "1" ]; then
    test -n "$(adb shell pidof com.mehrnet.bamdad | tr -d '\r')"
    adb logcat -d -v threadtime > "$OUT/full-logcat.txt" || true
    ! grep -q 'FATAL EXCEPTION' "$OUT/full-logcat.txt"
    echo 'native-probe-smoke-ok'
    exit 0
fi

SIZE=$(adb shell wm size | tr -d '\r' | awk -F' ' '{print $NF}')
W=$(echo "$SIZE" | cut -dx -f1)
H=$(echo "$SIZE" | cut -dx -f2)
echo "screen ${W}x${H}"

CONSENT=$(find /home/runner/work -type f -name 'android-consent.py' -print -quit)
consented=false
for offset in 225 195 255; do
    adb shell input tap $((W * 86 / 100)) $((H - offset))
    sleep 3
    for _ in 1 2 3 4 5 6; do
        adb shell uiautomator dump /sdcard/window.xml >/dev/null 2>&1 || true
        adb pull /sdcard/window.xml "$OUT/window.xml" >/dev/null 2>&1 || true
        if python3 "$CONSENT" "$OUT/window.xml" | tee "$OUT/consent.txt" | grep -q 'tapping'; then
            consented=true
            break
        fi
        sleep 2
    done
    if $consented; then
        break
    fi
done
adb exec-out screencap -p > "$OUT/connect-tap.png"

sleep 8
adb exec-out screencap -p > "$OUT/after.png"
adb logcat -d -v threadtime > "$OUT/full-logcat.txt" || true

ui_connected=false
for _ in $(seq 1 10); do
    if grep -q 'to=connected' "$OUT/full-logcat.txt" 2>/dev/null ||
        adb logcat -d -v threadtime 2>/dev/null | grep -q 'to=connected'; then
        ui_connected=true
        break
    fi
    sleep 1
done
if ! $ui_connected; then
    echo 'ui-stuck-connecting'
    grep -Ei 'transition:|BamdadTunnel|BamdadAmnezia|handshake' "$OUT/full-logcat.txt" | tail -100 || true
    exit 1
fi
echo 'ui-connected-ok'

echo '--- interfaces ---'
adb shell ip addr show tun0 || true
echo '--- logcat ---'
grep -Ei 'BamdadTunnel|BamdadAmnezia|GoBackend|WireGuard|Amnezia|FATAL EXCEPTION|AndroidRuntime' "$OUT/full-logcat.txt" | tail -80 || true

test -n "$(adb shell pidof com.mehrnet.bamdad | tr -d '\r')"
! grep -q 'FATAL EXCEPTION' "$OUT/full-logcat.txt"
if ! adb shell ip addr show tun0 2>/dev/null | grep -q 'inet '; then
    echo 'native-tun-missing'
    exit 1
fi
echo 'native-tun-up'

check_tunnel_options "$OUT"

# Country bypass: 2.144.0.0/14 is in the bundled IR list and the seed store has
# bypass_countries = [IR]. It must stay on the physical link even though the
# client AllowedIPs covers 2.0.0.0/7.
adb shell ip route get 2.144.0.1 > "$OUT/route-country.txt" 2>&1 || true
if grep -q 'tun' "$OUT/route-country.txt"; then
    echo 'country-bypass-captured-by-tunnel'
    cat "$OUT/route-country.txt" || true
    adb shell ip route show table all > "$OUT/routes-country.txt" 2>&1 || true
    exit 1
fi
echo 'country-bypass-route-ok'

NETCHECK=$(find "${NETCHECK_DIR:-netcheck}" -type f -name 'bamdad-netcheck' -print -quit 2>/dev/null || true)
if [ -n "$NETCHECK" ]; then
    adb push "$NETCHECK" /data/local/tmp/bamdad-netcheck >/dev/null
    adb shell chmod 755 /data/local/tmp/bamdad-netcheck
    if adb shell /data/local/tmp/bamdad-netcheck example.com 80 2>&1 | tee "$OUT/netcheck.txt" | grep -q 'HTTP/1'; then
        echo 'native-traffic-ok'
    else
        echo 'native-traffic-failed'
        exit 1
    fi
else
    echo 'bamdad-netcheck not found; skipping native traffic assertion'
fi

# Disconnect and verify the TUN is gone.
adb shell input tap $((W * 86 / 100)) $((H - 180))
sleep 5
adb exec-out screencap -p > "$OUT/disconnected.png"
adb logcat -d -v threadtime > "$OUT/full-logcat.txt" || true
if adb shell ip addr show tun0 2>/dev/null | grep -q 'inet '; then
    echo 'native-tun-still-up'
    exit 1
fi
echo 'native-disconnect-ok'

# A peer that never completes a handshake must stay out of Connected. The old
# GoBackend UP state painted the bar green before any handshake and only timed
# out after 30 s; this negative case catches that regression.
echo '--- dead peer stays Connecting ---'
python3 - "$OUT/profiles.json" "$OUT/profiles-dead.json" <<'PY'
import json, sys
store = json.load(open(sys.argv[1]))
for profile in store.get("profiles", []):
    if profile.get("id") != "wg-test":
        continue
    raw = profile.get("raw_config") or ""
    lines = []
    for line in raw.splitlines():
        if line.strip().lower().startswith("endpoint") and "=" in line:
            host = line.split("=", 1)[1].strip().rsplit(":", 1)[0]
            line = "Endpoint = " + host + ":51821"
        lines.append(line)
    profile["raw_config"] = "\n".join(lines)
json.dump(store, open(sys.argv[2], "w"))
PY
adb shell am force-stop com.mehrnet.bamdad
adb shell "run-as com.mehrnet.bamdad sh -c 'cat > $DATA_DIR/profiles.json'" \
    < "$OUT/profiles-dead.json"
adb shell pm grant com.mehrnet.bamdad android.permission.POST_NOTIFICATIONS || true
adb logcat -c
launch_app >/dev/null
sleep 2
adb shell am broadcast -a com.mehrnet.bamdad.E2E_CONNECT \
    --es action connect --es id wg-test >/dev/null
sleep 24
adb logcat -d -v threadtime > "$OUT/dead-peer-logcat.txt" || true
if grep -q 'to=connected' "$OUT/dead-peer-logcat.txt"; then
    echo 'dead-peer-showed-connected'
    grep -Ei 'transition:|BamdadTunnel|BamdadAmnezia|handshake' "$OUT/dead-peer-logcat.txt" | tail -80 || true
    exit 1
fi
if ! grep -q 'to=failed' "$OUT/dead-peer-logcat.txt"; then
    echo 'dead-peer-did-not-fail'
    grep -Ei 'transition:|BamdadTunnel|BamdadAmnezia|handshake' "$OUT/dead-peer-logcat.txt" | tail -80 || true
    exit 1
fi
echo 'dead-peer-rejected-ok'
adb shell am force-stop com.mehrnet.bamdad || true
