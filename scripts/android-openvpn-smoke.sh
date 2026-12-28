#!/usr/bin/env bash
# Android smoke test for the OpenVPN 3 backend. Seeds an inline .ovpn that
# points at the host OpenVPN test server, connects, and verifies the tun.
set -euo pipefail

OUT=/tmp/bamdad-ovpn-smoke
rm -rf "$OUT"
mkdir -p "$OUT"

. "$(dirname "$0")/android-check-tunnel-options.sh"

APK=$(find /home/runner/work -type f -name 'app-debug.apk' -print -quit)
test -f "$APK"
adb install -r "$APK"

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

HTTP_PORT=18080
TUN_GATEWAY=${BAMDAD_OVPN_GATEWAY:-10.9.0.1}
sudo python3 -m http.server "$HTTP_PORT" --bind "$TUN_GATEWAY" \
    > "$OUT/host-http.log" 2>&1 &
HTTP_PID=$!
cleanup_http() {
    sudo kill "$HTTP_PID" 2>/dev/null || true
}
trap cleanup_http EXIT
sleep 1

# Create the data dir first, then seed an OpenVPN profile.
launch_app >/dev/null 2>&1 || true
sleep 3
adb shell am force-stop com.mehrnet.bamdad || true
DATA_DIR=/data/user/0/com.mehrnet.bamdad/files
adb shell run-as com.mehrnet.bamdad mkdir -p "$DATA_DIR"
CLIENT=${BAMDAD_OVPN_CLIENT:-/tmp/bamdad-ovpn/client-tcp.ovpn}
test -f "$CLIENT"
python3 - "$CLIENT" > "$OUT/profiles.json" <<'PY'
import json, os, sys
config = open(sys.argv[1]).read()
user_like = os.environ.get("BAMDAD_SMOKE_USER_LIKE") == "1"
custom_dns = ""
split_mode = "exclude"
bypass_cidrs = ("1.1.1.1/32," + ",".join(
    f"198.18.{i % 16}.{i // 16 + 1}.1/32" for i in range(128)
)) if user_like else "203.0.113.0/24"
if not user_like:
    custom_dns = "9.9.9.9"
    split_mode = "off"
store = {
    "settings": {
        "socks_port": 10808,
        "http_port": 10809,
        "system_proxy": False,
        "api_addr": "127.0.0.1",
        "accent": "cyan",
        "theme": "dark",
        "custom_dns": custom_dns,
        "bypass_cidrs": bypass_cidrs,
        "split_mode": split_mode,
    },
    "profiles": [{
        "id": "ovpn-test",
        "name": "Test \u00b7 OpenVPN",
        "core": "xray",
        "transport": "openvpn",
        "protocol": "openvpn",
        "address": "10.0.2.2",
        "port": 1194,
        "raw_config": config,
        "auth_user": "bamdad",
        "auth_pass": "ovpn-secret",
        "source": None,
    }],
    "selected": "Test \u00b7 OpenVPN",
    "selected_id": "ovpn-test",
    "default_group_name": "Default",
    "group_order": {},
}
print(json.dumps(store))
PY
adb shell "run-as com.mehrnet.bamdad sh -c 'cat > $DATA_DIR/profiles.json'" \
    < "$OUT/profiles.json"
adb push "$CLIENT" /data/local/tmp/bamdad-probe.ovpn >/dev/null
adb shell run-as com.mehrnet.bamdad cp /data/local/tmp/bamdad-probe.ovpn "$DATA_DIR/probe.ovpn"
adb shell pm grant com.mehrnet.bamdad android.permission.POST_NOTIFICATIONS || true
adb shell settings put global hide_error_dialogs 1 || true
adb shell am broadcast -a android.intent.action.CLOSE_SYSTEM_DIALOGS || true
adb logcat -c

launch_app
sleep 8
adb exec-out screencap -p > "$OUT/before.png"

# Exercise the userspace OpenVPN probe before connecting: OpenVPN 3 writes IP
# packets to a socketpair, the Go netstack exposes SOCKS5, and the HTTPS HEAD
# must reach gstatic without taking the VpnService slot.
echo 'native-probe: starting userspace OpenVPN request'
adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --es path "$DATA_DIR/probe.ovpn" \
    --es kind openvpn \
    --es username bamdad \
    --es password ovpn-secret 2>&1 | tail -1
PROBE_LOG=""
for _ in $(seq 1 25); do
    PROBE_LOG=$(adb logcat -d -s BamdadNativeProbe:I '*:S' | tr -d '\r')
    if echo "$PROBE_LOG" | grep -q 'native-probe-ok'; then
        echo "$PROBE_LOG" | tail -1
        break
    fi
    if echo "$PROBE_LOG" | grep -q 'native-probe-failed'; then
        echo "$PROBE_LOG" | tail -1
        echo 'native-probe-failed'
        adb logcat -d -v threadtime > "$OUT/probe-fail-logcat.txt" || true
        grep -Ei 'BamdadNativeProbe|BamdadOpenVpnProbe|BamdadOpenVpn|OpenVPN|JNI DETECTED|FATAL|runtime.cc|native-probe' \
            "$OUT/probe-fail-logcat.txt" | tail -160 || true
        exit 1
    fi
    sleep 2
done
if ! echo "$PROBE_LOG" | grep -q 'native-probe-ok'; then
    echo 'native-probe-timeout'
    adb logcat -d -v threadtime > "$OUT/probe-fail-logcat.txt" || true
    echo "probe log: $PROBE_LOG"
    grep -Ei 'BamdadNativeProbe|BamdadOpenVpnProbe|BamdadOpenVpn|OpenVPN|JNI DETECTED|FATAL|runtime.cc|native-probe' \
        "$OUT/probe-fail-logcat.txt" | tail -160 || true
    exit 1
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

sleep 15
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
    grep -Ei 'transition:|BamdadTunnel|BamdadOpenVpn' "$OUT/full-logcat.txt" | tail -100 || true
    exit 1
fi
echo 'ui-connected-ok'

echo '--- interfaces ---'
adb shell ip addr show tun0 || true
echo '--- routes ---'
adb shell ip route show table all | head -60 || true
echo '--- connectivity ---'
adb shell dumpsys connectivity > "$OUT/connectivity.txt" 2>&1 || true
grep -E 'NetworkAgentInfo.*VPN|InterfaceName: tun' "$OUT/connectivity.txt" | head -10 || true
echo '--- host network ---'
curl -m 8 -sS -o /dev/null -w 'host-https-example=%{http_code}\n' https://example.com/ || true
curl -m 8 -sS -o /dev/null -w 'host-https-1111=%{http_code}\n' https://1.1.1.1/cdn-cgi/trace || true
sudo iptables -t nat -L POSTROUTING -v -n 2>&1 | head -20 || true
sudo iptables -L FORWARD -v -n 2>&1 | head -20 || true
echo '--- logcat ---'
grep -Ei 'BamdadOpenVpn|BamdadTunnel|public exit|FATAL EXCEPTION|AndroidRuntime|OpenVPN' \
    "$OUT/full-logcat.txt" | tail -120 || true

test -n "$(adb shell pidof com.mehrnet.bamdad | tr -d '\r')"
if grep -q 'FATAL EXCEPTION' "$OUT/full-logcat.txt"; then
    echo 'app-crashed'
    exit 1
fi
if ! grep -q 'BamdadOpenVpn: event CONNECTED' "$OUT/full-logcat.txt"; then
    echo 'openvpn-not-connected'
    exit 1
fi
if ! adb shell ip addr show tun0 2>/dev/null | grep -q 'inet '; then
    echo 'openvpn-tun-missing'
    exit 1
fi
echo 'openvpn-tun-up'

if [ "${BAMDAD_SMOKE_USER_LIKE:-0}" = "1" ]; then
    check_user_like_tunnel_options "$OUT"
else
    check_tunnel_options "$OUT"
fi

# The app's own UID must also be captured by the live tunnel (no proxy is
# used): this is the path used by the health probe and exit lookup.
echo 'openvpn-app-http: requesting example.com from the app UID'
adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --es httpUrl 'https://example.com/' >/dev/null
APP_HTTP=""
for _ in $(seq 1 20); do
    APP_HTTP=$(adb logcat -d -s BamdadNativeProbe:I '*:S' | tr -d '\r')
    if echo "$APP_HTTP" | grep -qE 'native-http-ok|native-http-failed'; then
        break
    fi
    sleep 1
done
echo "$APP_HTTP" | grep -E 'native-http-' | tail -2 || true
if ! echo "$APP_HTTP" | grep -q 'native-http-ok'; then
    echo 'openvpn-app-http-failed'
    exit 1
fi
echo 'openvpn-app-http-ok'

# Real HTTP from another UID (adb shell) through the tunnel: first to the
# OpenVPN gateway's local HTTP server (proves TCP over the tunnel), then to
# the internet (proves server forwarding/NAT).
NETCHECK=$(find "${NETCHECK_DIR:-netcheck}" -type f -name 'bamdad-netcheck' -print -quit 2>/dev/null || true)
if [ -n "$NETCHECK" ]; then
    adb push "$NETCHECK" /data/local/tmp/bamdad-netcheck >/dev/null
    adb shell chmod 755 /data/local/tmp/bamdad-netcheck
    if adb shell /data/local/tmp/bamdad-netcheck "$TUN_GATEWAY" "$HTTP_PORT" 2>&1 \
        | tee "$OUT/netcheck-gateway.txt" | grep -q 'HTTP/1'; then
        echo 'openvpn-gateway-traffic-ok'
    else
        echo 'openvpn-gateway-traffic-failed'
        cat "$OUT/host-http.log" 2>/dev/null || true
        exit 1
    fi
    if adb shell /data/local/tmp/bamdad-netcheck example.com 80 2>&1 \
        | tee "$OUT/netcheck.txt" | grep -q 'HTTP/1'; then
        echo 'openvpn-traffic-ok'
    else
        echo 'openvpn-traffic-failed'
        exit 1
    fi
else
    echo 'bamdad-netcheck not found; skipping native traffic assertion'
fi

# The userspace OpenVPN probe shares the process-global native core with the
# live VpnService. While an OpenVPN tunnel is live the probe must be refused,
# not allowed to tear down the user's connection.
echo 'openvpn-live-probe-guard: starting rejected probe request'
adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --es path "$DATA_DIR/probe.ovpn" \
    --es kind openvpn \
    --es username bamdad \
    --es password ovpn-secret >/dev/null
guard_ok=false
for _ in $(seq 1 10); do
    GUARD_LOG=$(adb logcat -d -v threadtime | tr -d '\r')
    if echo "$GUARD_LOG" | grep -q 'native-probe-failed backend did not start'; then
        guard_ok=true
        break
    fi
    sleep 1
done
if ! $guard_ok; then
    echo 'openvpn-live-probe-not-guarded'
    exit 1
fi
if ! adb shell ip addr show tun0 2>/dev/null | grep -q 'inet '; then
    echo 'openvpn-live-probe-killed-tunnel'
    exit 1
fi
echo 'openvpn-live-probe-guard-ok'

# Native JNI logs from OpenVPN can burst hundreds of certificate/option lines
# per reconnect. Verify the Rust-side throttle keeps a bounded number and
# reports the suppressed remainder instead of flooding the UI event loop.
echo 'native-log-throttle: starting burst'
adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --ez logBurst true >/dev/null
burst_ok=false
for _ in $(seq 1 10); do
    BURST_LOG=$(adb logcat -d -v threadtime | tr -d '\r')
    if echo "$BURST_LOG" | grep -q 'log lines suppressed'; then
        burst_ok=true
        break
    fi
    sleep 1
done
if ! $burst_ok; then
    echo 'native-log-throttle-missing'
    echo "$BURST_LOG" | grep -Ei 'native-log-burst|suppressed' | tail -20 || true
    exit 1
fi
echo "$BURST_LOG" | grep 'log lines suppressed' | tail -1
echo 'native-log-throttle-ok'

# The public exit lookup runs through the tunnel; report whether it resolved.
public_ip=false
for _ in $(seq 1 8); do
    adb logcat -d -v threadtime > "$OUT/full-logcat.txt" || true
    if grep -Eq 'public exit: [0-9]+\.[0-9]+\.[0-9]+\.[0-9]+' "$OUT/full-logcat.txt"; then
        public_ip=true
        break
    fi
    sleep 3
done
if $public_ip; then
    echo 'public-exit-ip-ok'
else
    echo 'public-exit-ip-missing'
fi
