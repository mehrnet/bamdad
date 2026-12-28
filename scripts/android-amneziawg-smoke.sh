#!/usr/bin/env bash
# Android smoke test for the native AmneziaWG backend.
# Starts the GoBackend from a seeded .conf and verifies the VpnService TUN.
set -euo pipefail

OUT=/tmp/bamdad-awg-smoke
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

# Create the data dir first, then seed a native AmneziaWG profile.
launch_app >/dev/null 2>&1 || true
sleep 3
adb shell am force-stop com.mehrnet.bamdad || true
DATA_DIR=/data/user/0/com.mehrnet.bamdad/files
adb shell run-as com.mehrnet.bamdad mkdir -p "$DATA_DIR"
AWG_PROBE=${BAMDAD_AWG_PROBE_CONF:-/tmp/bamdad-awg/probe.conf}
AWG_PROBE_DUAL=${BAMDAD_AWG_PROBE_DUAL_CONF:-/tmp/bamdad-awg/probe-dual.conf}
AWG_PROFILE=${BAMDAD_AWG_PROFILE_CONF:-/tmp/bamdad-awg/client-user.conf}
test -f "$AWG_PROBE"
test -f "$AWG_PROBE_DUAL"
test -f "$AWG_PROFILE"
python3 - "$AWG_PROFILE" > "$OUT/profiles.json" <<'PY'
import json, os, sys
conf = open(sys.argv[1]).read()
user_like = os.environ.get("BAMDAD_SMOKE_USER_LIKE") == "1"
custom_dns = ""
split_mode = "exclude"
bypass_cidrs = ("1.1.1.1/32," + ",".join(
    f"198.18.{i % 16}.{i // 16 + 1}/32" for i in range(128)
)) if user_like else "192.168.0.0/16, 203.0.113.0/24"
if not user_like:
    custom_dns = "9.9.9.9"
    split_mode = "off"
store = {
    "settings": {
        "socks_port": 10808,
        "http_port": 10809,
        "system_proxy": False,
        "api_addr": "127.0.0.1",
        "accent": "pink",
        "theme": "dark",
        "custom_dns": custom_dns,
        "bypass_cidrs": bypass_cidrs,
        "split_mode": split_mode,
    },
    "profiles": [{
        "id": "awg-test",
        "name": "Test \u00b7 AmneziaWG",
        "core": "sing-box",
        "transport": "amneziawg",
        "protocol": "amneziawg",
        "address": "10.0.2.2",
        "port": 51821,
        "raw_config": conf,
        "source": None,
    }],
    "selected": "Test \u00b7 AmneziaWG",
    "selected_id": "awg-test",
    "default_group_name": "Default",
    "group_order": {},
}
print(json.dumps(store))
PY
adb shell "run-as com.mehrnet.bamdad sh -c 'cat > $DATA_DIR/profiles.json'" \
    < "$OUT/profiles.json"
adb push "$AWG_PROBE" /data/local/tmp/bamdad-probe.conf >/dev/null
adb shell run-as com.mehrnet.bamdad cp /data/local/tmp/bamdad-probe.conf "$DATA_DIR/probe.conf"
adb push "$AWG_PROBE_DUAL" /data/local/tmp/bamdad-probe-dual.conf >/dev/null
adb shell run-as com.mehrnet.bamdad cp /data/local/tmp/bamdad-probe-dual.conf "$DATA_DIR/probe-dual.conf"
adb shell pm grant com.mehrnet.bamdad android.permission.POST_NOTIFICATIONS || true
adb shell settings put global hide_error_dialogs 1 || true
adb shell am broadcast -a android.intent.action.CLOSE_SYSTEM_DIALOGS || true
adb logcat -c

launch_app
sleep 8
adb exec-out screencap -p > "$OUT/before.png"

# Exercise the userspace AmneziaWG probe before connecting.
echo 'native-probe: starting userspace AmneziaWG request'
adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --es path "$DATA_DIR/probe.conf" 2>&1 | tail -1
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
    adb logcat -d -v threadtime > "$OUT/probe-fail-logcat.txt" || true
    echo "probe log: $PROBE_LOG"
    grep -Ei 'BamdadNativeProbe|BamdadAmnezia|GoBackend|JNI DETECTED|FATAL|runtime.cc|native-probe' \
        "$OUT/probe-fail-logcat.txt" | tail -160 || true
    exit 1
fi

HTTP_PORT=18080
sudo python3 -m http.server "$HTTP_PORT" --bind 10.77.77.1 \
    > "$OUT/host-http.log" 2>&1 &
HTTP_PID=$!
cleanup_http() {
    sudo kill "$HTTP_PID" 2>/dev/null || true
}
trap cleanup_http EXIT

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
echo '--- connectivity ---'
adb shell dumpsys connectivity > "$OUT/connectivity.txt" 2>&1 || true
grep -E 'NetworkAgentInfo.*VPN|InterfaceName: tun' "$OUT/connectivity.txt" | head -10 || true
echo '--- host network ---'
curl -m 8 -sS -o /dev/null -w 'host-https-example=%{http_code}\n' https://example.com/ || true
curl -m 8 -sS -o /dev/null -w 'host-https-1111=%{http_code}\n' https://1.1.1.1/cdn-cgi/trace || true
sudo iptables -t nat -L POSTROUTING -v -n 2>&1 | head -20 || true
echo '--- logcat ---'
grep -Ei 'BamdadTunnel|BamdadAmnezia|GoBackend|AmneziaWG|Amnezia|FATAL EXCEPTION|AndroidRuntime' "$OUT/full-logcat.txt" | tail -80 || true

test -n "$(adb shell pidof com.mehrnet.bamdad | tr -d '\r')"
! grep -q 'FATAL EXCEPTION' "$OUT/full-logcat.txt"
if ! adb shell ip addr show tun0 2>/dev/null | grep -q 'inet '; then
    echo 'native-tun-missing'
    exit 1
fi
echo 'native-tun-up'

if [ "${BAMDAD_SMOKE_USER_LIKE:-0}" = "1" ]; then
    check_user_like_tunnel_options "$OUT"
else
    check_tunnel_options "$OUT"
fi
if grep -q '::/0 -> :: tun0' "$OUT/connectivity.txt"; then
    echo 'ipv6-route-blackholes-tunnel'
    exit 1
fi
NETCHECK=$(find "${NETCHECK_DIR:-netcheck}" -type f -name 'bamdad-netcheck' -print -quit 2>/dev/null || true)
if [ -n "$NETCHECK" ]; then
    adb push "$NETCHECK" /data/local/tmp/bamdad-netcheck >/dev/null
    adb shell chmod 755 /data/local/tmp/bamdad-netcheck
    WARM_START=$(date +%s%3N)
    if adb shell /data/local/tmp/bamdad-netcheck www.gstatic.com 80 2>&1 \
        | tee "$OUT/netcheck-warmup.txt" | grep -q 'HTTP/1'; then
        WARM_END=$(date +%s%3N)
        echo "native-dns-warmup-ok ms=$((WARM_END - WARM_START))"
    else
        echo 'native-dns-warmup-failed'
        exit 1
    fi
fi

# Probe a stored AmneziaWG config while the live tunnel owns the VpnService.
# Its endpoint must stay on the physical route and the Go netstack's UDP
# socket must be bound off the VPN; otherwise this handshake loops into the
# tunnel and times out.
echo 'native-probe-connected: starting userspace AmneziaWG request'
adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --es path "$DATA_DIR/probe.conf" >/dev/null
CONNECTED_PROBE_LOG=""
for _ in $(seq 1 20); do
    CONNECTED_PROBE_LOG=$(adb logcat -d -s BamdadNativeProbe:I '*:S' | tr -d '\r')
    if echo "$CONNECTED_PROBE_LOG" | grep -q 'native-probe-ok'; then
        echo "$CONNECTED_PROBE_LOG" | tail -1
        break
    fi
    if echo "$CONNECTED_PROBE_LOG" | grep -q 'native-probe-failed'; then
        echo "$CONNECTED_PROBE_LOG" | tail -1
        echo 'connected-native-probe-failed'
        exit 1
    fi
    sleep 2
done
if ! echo "$CONNECTED_PROBE_LOG" | grep -q 'native-probe-ok'; then
    echo 'connected-native-probe-timeout'
    echo "probe log: $CONNECTED_PROBE_LOG"
    adb logcat -d | grep -Ei 'BamdadNativeProbe|BamdadAmnezia|GoBackend' | tail -60 || true
    exit 1
fi
echo 'connected-native-probe-ok'

# Exercise the production Rust probe path (not just the debug receiver's
# direct HTTPS request) with a dual-stack profile while the live tunnel is up.
echo 'native-probe-rust: starting production userspace AmneziaWG probe'
adb logcat -c
adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
    --es path "$DATA_DIR/probe-dual.conf" --ez rust true >/dev/null
RUST_PROBE_LOG=""
for _ in $(seq 1 20); do
    RUST_PROBE_LOG=$(adb logcat -d -s BamdadNativeProbe:I '*:S' | tr -d '\r')
    if echo "$RUST_PROBE_LOG" | grep -q 'native-probe-rust-ok'; then
        echo "$RUST_PROBE_LOG" | grep 'native-probe-rust-ok' | tail -1
        break
    fi
    if echo "$RUST_PROBE_LOG" | grep -q 'native-probe-rust-failed'; then
        echo "$RUST_PROBE_LOG" | grep 'native-probe-rust-failed' | tail -1
        adb logcat -d -v threadtime > "$OUT/rust-probe-fail-logcat.txt" || true
        grep -Ei 'BamdadNativeProbe|BamdadAmnezia|BamdadTunnel|GoBackend|native probe|native-probe' \
            "$OUT/rust-probe-fail-logcat.txt" | tail -160 || true
        exit 1
    fi
    sleep 2
done
if ! echo "$RUST_PROBE_LOG" | grep -q 'native-probe-rust-ok'; then
    echo 'native-probe-rust-timeout'
    adb logcat -d -v threadtime > "$OUT/rust-probe-fail-logcat.txt" || true
    grep -Ei 'BamdadNativeProbe|BamdadAmnezia|BamdadTunnel|GoBackend|native probe|native-probe' \
        "$OUT/rust-probe-fail-logcat.txt" | tail -160 || true
    exit 1
fi
echo 'native-probe-rust-ok'

# Bypass routes: user bypass CIDRs and the profile endpoint (10.0.2.2/32, kept
# reachable off the tunnel so probes and handshakes do not loop back into it)
# must be cut out of AllowedIPs = 0.0.0.0/0.
BYPASS_LINE=$(grep -a -o 'BamdadAmnezia: bypass .*' "$OUT/full-logcat.txt" | tail -1 || true)
if [ -z "$BYPASS_LINE" ]; then
    echo 'bypass-routes-missing'
    exit 1
fi
echo "$BYPASS_LINE"
if [ "${BAMDAD_SMOKE_USER_LIKE:-0}" = "1" ]; then
    if echo "$BYPASS_LINE" | grep -q '^BamdadAmnezia: bypass .* -> .* prefixes$'; then
        echo 'bypass-routes-ok'
    else
        echo 'bypass-routes-malformed'
        exit 1
    fi
else
python3 - "$BYPASS_LINE" <<'PYCHECK'
import ipaddress
import sys

line = sys.argv[1]
if '->' not in line:
    print('bypass-routes-malformed')
    sys.exit(1)
detail = line.split('->', 1)[1].strip()
expected = [ipaddress.ip_network('0.0.0.0/0'), ipaddress.ip_network('::/0')]
for cidr in ('192.168.0.0/16', '203.0.113.0/24', '10.0.2.2/32'):
    excluded = ipaddress.ip_network(cidr)
    rewritten = []
    for network in expected:
        if excluded.version == network.version and excluded.subnet_of(network):
            rewritten.extend(network.address_exclude(excluded))
        else:
            rewritten.append(network)
    expected = rewritten
expected = set(expected)
if detail.endswith(' prefixes'):
    count = int(detail.split()[0])
    if count != len(expected):
        print('bypass-routes-count-mismatch', count, len(expected))
        sys.exit(1)
else:
    got = {ipaddress.ip_network(c.strip()) for c in detail.split(',') if c.strip()}
    if got != expected:
        print('bypass-routes-mismatch', sorted(map(str, got)))
        sys.exit(1)
print('bypass-routes-ok')
PYCHECK
fi

# The obfuscated handshake is what actually proves the AmneziaWG path; ask the
# server side whether it ever saw the client. PersistentKeepalive in the client
# config drives the handshake without extra traffic.
AWG_BIN=${BAMDAD_AWG_DIR:-/tmp/bamdad-awg}/bin
if [ -x "$AWG_BIN/awg" ]; then
    handshake=false
    for _ in $(seq 1 12); do
        if sudo env PATH="$AWG_BIN:$PATH" awg show awg0 2>/dev/null \
            | grep -Eq 'latest handshake: (Now|[0-9])'; then
            handshake=true
            break
        fi
        sleep 5
    done
    sudo env PATH="$AWG_BIN:$PATH" awg show awg0 > "$OUT/awg-show.txt" 2>&1 || true
    grep -Ei 'handshake|transfer' "$OUT/awg-show.txt" || true
    if ! $handshake; then
        echo 'amneziawg-handshake-missing'
        exit 1
    fi
    echo 'amneziawg-handshake-ok'
else
    echo 'awg CLI not found; skipping handshake assertion'
fi

# The app's own UID must also be captured by the live tunnel (no proxy is
# used): this is the path used by the health probe and exit lookup.
app_http_once() {
    adb logcat -c
    adb shell am broadcast -n com.mehrnet.bamdad/.NativeProbeSmokeReceiver \
        --es httpUrl 'https://example.com/' >/dev/null
    local log=""
    for _ in $(seq 1 20); do
        log=$(adb logcat -d -s BamdadNativeProbe:I '*:S' | tr -d '\r')
        if echo "$log" | grep -qE 'native-http-ok|native-http-failed'; then
            break
        fi
        sleep 1
    done
    echo "$log"
}
if command -v tcpdump >/dev/null 2>&1; then
    sudo timeout 25 tcpdump -i awg0 -n -l > "$OUT/awg0-tcpdump.txt" 2>&1 &
fi
echo 'native-app-http: requesting example.com from the app UID'
APP_HTTP=$(app_http_once)
echo "$APP_HTTP" | grep -E 'native-http-' | tail -2 || true
if ! echo "$APP_HTTP" | grep -q 'native-http-ok'; then
    echo 'native-app-http-failed'
    exit 1
fi
FIRST_HTTP_MS=$(echo "$APP_HTTP" | grep -o 'native-http-ok.*' | sed -n 's/.* ms=\([0-9][0-9]*\).*/\1/p' | tail -1)
echo "native-app-http-first ms=${FIRST_HTTP_MS:-unknown}"
sleep 1
SECOND_HTTP=$(app_http_once)
echo "$SECOND_HTTP" | grep -E 'native-http-' | tail -2 || true
if ! echo "$SECOND_HTTP" | grep -q 'native-http-ok'; then
    echo 'native-app-http-second-failed'
    exit 1
fi
SECOND_HTTP_MS=$(echo "$SECOND_HTTP" | grep -o 'native-http-ok.*' | sed -n 's/.* ms=\([0-9][0-9]*\).*/\1/p' | tail -1)
if [ -n "$SECOND_HTTP_MS" ] && [ "$SECOND_HTTP_MS" -gt 6000 ]; then
    echo "native-app-http-too-slow ms=$SECOND_HTTP_MS"
    exit 1
fi
echo 'native-app-http-ok'

if [ -n "$NETCHECK" ]; then
    if adb shell /data/local/tmp/bamdad-netcheck 10.77.77.1 "$HTTP_PORT" 2>&1 \
        | tee "$OUT/netcheck-gateway.txt" | grep -q 'HTTP/1'; then
        echo 'native-gateway-traffic-ok'
    else
        echo 'native-gateway-traffic-failed'
        cat "$OUT/host-http.log" 2>/dev/null || true
        exit 1
    fi
    FRESH_START=$(date +%s%3N)
    if adb shell /data/local/tmp/bamdad-netcheck www.gstatic.com 80 2>&1 \
        | tee "$OUT/netcheck-fresh.txt" | grep -q 'HTTP/1'; then
        FRESH_END=$(date +%s%3N)
        echo "native-fresh-dns-traffic-ok ms=$((FRESH_END - FRESH_START))"
    else
        echo 'native-fresh-dns-traffic-failed'
        exit 1
    fi
    if adb shell /data/local/tmp/bamdad-netcheck example.com 80 2>&1 \
        | tee "$OUT/netcheck.txt" | grep -q 'HTTP/1'; then
        echo 'native-traffic-ok'
    else
        echo 'native-traffic-failed'
        exit 1
    fi
else
    echo 'bamdad-netcheck not found; skipping native traffic assertion'
fi
if [ -f "$OUT/awg0-tcpdump.txt" ]; then
    echo '--- awg0 tcpdump ---'
    tail -120 "$OUT/awg0-tcpdump.txt" || true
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
