#!/usr/bin/env bash
# Native-TUN smoke for the OpenVPN sidecar.
#
# The privileged helper creates a TUN, routes the default into it, and runs the
# Go supervisor with the device as fd 3. The OpenVPN 3 core reads/writes that
# fd directly; there is no tun2socks and no gVisor netstack.
#
#   sudo BAMDAD_OVPN_DIR=/tmp/bamdad-ovpn \
#     scripts/test-openvpn-native-tun.sh <bamdad-ovpn> <bamdad-ovpn-core>
set -euo pipefail

BIN="${1:?usage: test-openvpn-native-tun.sh <bamdad-ovpn> <bamdad-ovpn-core>}"
CORE="${2:?usage: test-openvpn-native-tun.sh <bamdad-ovpn> <bamdad-ovpn-core>}"
WORK="${BAMDAD_OVPN_DIR:-/tmp/bamdad-ovpn}"
HELPER="${BAMDAD_TUN_HELPER:-}"
STATS_PORT="${BAMDAD_OVPN_STATS_PORT:-18088}"
TUN_NAME="${BAMDAD_OVPN_NATIVE_TUN:-bamdad-native}"

if [[ -z "$HELPER" ]]; then
    HELPER="$(command -v bamdad-tun-helper || true)"
fi
if [[ -z "$HELPER" || ! -x "$HELPER" ]]; then
    echo "bamdad-tun-helper not found; set BAMDAD_TUN_HELPER" >&2
    exit 1
fi
if [[ "$(id -u)" -ne 0 ]]; then
    echo "run this smoke with sudo (the helper needs root)" >&2
    exit 1
fi

sed -e 's|^remote .*|remote 127.0.0.1 1194|' \
    "$WORK/client.ovpn" > "$WORK/client-native-host.ovpn"
AUTH="$WORK/native-auth.txt"
printf 'bamdad\novpn-secret\n' > "$AUTH"
chmod 600 "$AUTH"
# The helper drops to this user before exec'ing the sidecar.
RUN_UID="${SUDO_UID:-$(id -u)}"
RUN_GID="${SUDO_GID:-$(id -g)}"
chown "$RUN_UID:$RUN_GID" "$AUTH"

STATE="$WORK/native.state"
STOP="$WORK/native.stop"
LOG="$WORK/native.log"
rm -f "$STATE" "$STOP" "$LOG"
default_before="$(ip route show default)"

"$HELPER" up --name "$TUN_NAME" --address 10.8.0.2/24 --mtu 1400 \
    --no-ipv6 --no-default \
    --state "$STATE" --stop-file "$STOP" --parent-pid $$ \
    --uid "$RUN_UID" --gid "$RUN_GID" \
    --exec "$BIN" --native-tun --core "$CORE" \
        --config "$WORK/client-native-host.ovpn" \
        --auth-file "$AUTH" --stats-port "$STATS_PORT" \
    >"$LOG" 2>&1 &
HELPER_PID=$!
stop_helper() {
    echo stop >"$STOP" 2>/dev/null || true
    for _ in $(seq 1 40); do
        kill -0 "$HELPER_PID" 2>/dev/null || return 0
        sleep 0.25
    done
    kill "$HELPER_PID" 2>/dev/null || true
    for _ in $(seq 1 20); do
        kill -0 "$HELPER_PID" 2>/dev/null || return 0
        sleep 0.25
    done
    kill -9 "$HELPER_PID" 2>/dev/null || true
}
cleanup() {
    ip route del 1.1.1.1/32 dev "$TUN_NAME" 2>/dev/null || true
    if [[ -n "${SERVER_TUN:-}" ]]; then
        ip route del 10.8.0.2/32 dev "$SERVER_TUN" 2>/dev/null || true
    fi
    stop_helper
    wait "$HELPER_PID" 2>/dev/null || true
}
trap cleanup EXIT

ready=false
for _ in $(seq 1 90); do
    if grep -q 'OpenVPN connected on the helper-owned tun' "$LOG" 2>/dev/null; then
        ready=true
        break
    fi
    if ! kill -0 "$HELPER_PID" 2>/dev/null; then
        break
    fi
    sleep 1
done
if ! $ready; then
    echo "native-tun-not-connected" >&2
    cat "$LOG" >&2 || true
    exit 1
fi

# Only the test target goes through the TUN; the runner's default route stays
# untouched so a failed tunnel cannot cut the CI agent's own connection.
# The server and client run on the same host in CI, so the server's reply to
# 10.8.0.2 would otherwise follow the client's connected route back into its
# own TUN. Pin the server's virtual peer to the server's tun device.
SERVER_TUN="$(ip -4 -o addr show | awk '$4 ~ /^10\.8\.0\.1\// {print $2; exit}')"
if [[ -n "$SERVER_TUN" ]]; then
    ip route replace 10.8.0.2/32 dev "$SERVER_TUN"
fi
ip route replace 1.1.1.1/32 dev "$TUN_NAME"
echo "server tun: ${SERVER_TUN:-unknown}" >&2
echo "tun address: $(ip -4 addr show dev "$TUN_NAME" | tr '\n' ' ')" >&2
echo "tun route: $(ip route get 1.1.1.1)" >&2
sleep 1
echo "tun packets tx=$(cat /sys/class/net/"$TUN_NAME"/statistics/tx_packets 2>/dev/null) rx=$(cat /sys/class/net/"$TUN_NAME"/statistics/rx_packets 2>/dev/null)" >&2
if [[ -n "$SERVER_TUN" ]]; then
    echo "server tun packets rx=$(cat /sys/class/net/"$SERVER_TUN"/statistics/rx_packets 2>/dev/null) tx=$(cat /sys/class/net/"$SERVER_TUN"/statistics/tx_packets 2>/dev/null)" >&2
fi
code=""
for _ in $(seq 1 20); do
    code=$(curl --max-time 10 -sS -o /dev/null -w '%{http_code}' http://1.1.1.1 || true)
    if [[ "$code" == "200" || "$code" == "204" || "$code" == "301" || "$code" == "302" ]]; then
        break
    fi
    sleep 1
done
if [[ "$code" != "200" && "$code" != "204" && "$code" != "301" && "$code" != "302" ]]; then
    echo "native-tun-probe-failed: $code" >&2
    echo "final tun packets tx=$(cat /sys/class/net/"$TUN_NAME"/statistics/tx_packets 2>/dev/null) rx=$(cat /sys/class/net/"$TUN_NAME"/statistics/rx_packets 2>/dev/null)" >&2
    if [[ -n "${SERVER_TUN:-}" ]]; then
        echo "final server tun packets rx=$(cat /sys/class/net/"$SERVER_TUN"/statistics/rx_packets 2>/dev/null) tx=$(cat /sys/class/net/"$SERVER_TUN"/statistics/tx_packets 2>/dev/null)" >&2
    fi
    cat "$LOG" >&2 || true
    for pid in $(pgrep -f 'dist/bamdad-ovpn' 2>/dev/null || true); do
        echo "--- $pid $(tr '\0' ' ' </proc/$pid/cmdline 2>/dev/null) ---" >&2
        ls -l /proc/"$pid"/fd 2>/dev/null | head -20 >&2 || true
    done
    exit 1
fi

# The core reports tun bytes through the supervisor's /traffic endpoint.
stats=$(curl -sS "http://127.0.0.1:$STATS_PORT/traffic" || true)
python3 - "$stats" <<'PYSTATS'
import json
import sys

try:
    data = json.loads(sys.argv[1])
except json.JSONDecodeError:
    raise SystemExit("native-tun-stats-invalid: " + sys.argv[1])
up = int(data.get("up", 0))
down = int(data.get("down", 0))
if up <= 0 or down <= 0:
    raise SystemExit(f"native-tun-stats-empty: up={up} down={down}")
print(f"native-tun-stats-ok (up={up} down={down})")
PYSTATS

ip route del 1.1.1.1/32 dev "$TUN_NAME" 2>/dev/null || true
if [[ -n "${SERVER_TUN:-}" ]]; then
    ip route del 10.8.0.2/32 dev "$SERVER_TUN" 2>/dev/null || true
fi
stop_helper
wait "$HELPER_PID" 2>/dev/null || true
trap - EXIT

# The helper must restore the original default route (the exact string can
# change when the kernel normalizes it, so assert that the TUN is not the
# default and that a default route still exists).
default_after="$(ip route show default)"
if [[ -z "$default_after" ]]; then
    echo "native-tun-default-route-missing" >&2
    exit 1
fi
if [[ "$default_after" == *"dev $TUN_NAME"* ]]; then
    echo "native-tun-route-not-restored" >&2
    echo "before: $default_before" >&2
    echo "after:  $default_after" >&2
    exit 1
fi
if [[ -e "$STATE" ]]; then
    echo "native-tun-state-left-behind" >&2
    exit 1
fi

echo "openvpn-native-tun-ok (http $code)"
