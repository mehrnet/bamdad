#!/usr/bin/env bash
# Native-TUN smoke for the OpenVPN sidecar.
#
# The OpenVPN server runs on the host. The client lives in a network namespace
# behind a veth pair, so its kernel TUN and the server's TUN do not share a
# routing table. The helper creates the TUN inside the namespace, passes it as
# fd 3 to the sidecar, and the OpenVPN 3 core reads/writes the device
# directly; there is no tun2socks and no gVisor netstack.
#
#   sudo BAMDAD_OVPN_DIR=/tmp/bamdad-ovpn \
#     scripts/test-openvpn-native-tun.sh <bamdad-ovpn> <bamdad-ovpn-core>
set -euo pipefail

BIN="${1:?usage: test-openvpn-native-tun.sh <bamdad-ovpn> <bamdad-ovpn-core>}"
CORE="${2:?usage: test-openvpn-native-tun.sh <bamdad-ovpn> <bamdad-ovpn-core>}"
WORK="${BAMDAD_OVPN_DIR:-/tmp/bamdad-ovpn}"
HELPER="${BAMDAD_TUN_HELPER:-}"
NS="${BAMDAD_OVPN_NATIVE_NS:-bamdad-ovpn-native}"
HOST_IP=10.200.0.1
NS_IP=10.200.0.2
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

RUN_UID="${SUDO_UID:-$(id -u)}"
RUN_GID="${SUDO_GID:-$(id -g)}"

cleanup() {
    ip netns pids "$NS" 2>/dev/null | xargs -r kill 2>/dev/null || true
    ip netns del "$NS" 2>/dev/null || true
    ip link del veth-host 2>/dev/null || true
}
trap cleanup EXIT

ip netns del "$NS" 2>/dev/null || true
ip link del veth-host 2>/dev/null || true
ip netns add "$NS"
ip link add veth-host type veth peer name veth-ns
ip link set veth-ns netns "$NS"
ip addr add "$HOST_IP/24" dev veth-host
ip link set veth-host up
ip -n "$NS" link set lo up
ip -n "$NS" addr add "$NS_IP/24" dev veth-ns
ip -n "$NS" link set veth-ns up
ip -n "$NS" route add default via "$HOST_IP" dev veth-ns

sed -e "s|^remote .*|remote $HOST_IP 1194|" \
    "$WORK/client.ovpn" > "$WORK/client-native-host.ovpn"
AUTH="$WORK/native-auth.txt"
AUTH_NEXT="$WORK/native-auth-next.txt"
printf 'bamdad\novpn-secret\n' > "$AUTH"
chmod 600 "$AUTH"
chown "$RUN_UID:$RUN_GID" "$AUTH"

LOG="$WORK/native.log"
STATE="$WORK/native.state"
STOP="$WORK/native.stop"
RESTART="$WORK/native.restart"
rm -f "$LOG" "$STATE" "$STOP" "$RESTART"

# Bound the helper log (256 MiB) so a chatty run cannot fill /tmp.
# ulimit -f is in 1024-byte blocks; on overflow the helper gets SIGXFSZ.
(
    ulimit -f 262144 2>/dev/null || true
    exec ip netns exec "$NS" "$HELPER" up --name "$TUN_NAME" --address 10.255.0.1/24 \
        --mtu 1400 --no-ipv6 --no-default \
        --state "$STATE" --stop-file "$STOP" --parent-pid $$ \
        --control-file "$WORK/native.control" --control-ack "$WORK/native.ack" \
        --restart-file "$RESTART" \
        --uid "$RUN_UID" --gid "$RUN_GID" \
        --exec "$BIN" --native-tun --core "$CORE" \
            --control-file "$WORK/native.control" --control-ack "$WORK/native.ack" \
            --config "$WORK/client-native-host.ovpn" \
            --auth-file "$AUTH"
) >"$LOG" 2>&1 &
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
cleanup_all() {
    ip -n "$NS" route del 1.1.1.1/32 dev "$TUN_NAME" 2>/dev/null || true
    stop_helper
    wait "$HELPER_PID" 2>/dev/null || true
}
# Never dump the whole helper log: on a chatty run it can be hundreds of MB,
# and callers redirect stderr to a file (that is how 2.7G test logs happened).
dump_log() {
    [[ -f "$LOG" ]] || return 0
    local size
    size=$(stat -c %s "$LOG" 2>/dev/null || echo 0)
    if (( size > 262144 )); then
        echo "--- $LOG ($size bytes, last 64 KiB) ---" >&2
        tail -c 262144 "$LOG" >&2 || true
    else
        cat "$LOG" >&2 || true
    fi
}
trap cleanup_all EXIT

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
    dump_log
    exit 1
fi

# The server's pushed address must have replaced the helper's placeholder.
if ! ip -n "$NS" -4 addr show dev "$TUN_NAME" | grep -q '10.8.0.2/24'; then
    echo "native-tun-pushed-address-not-applied" >&2
    ip -n "$NS" -4 addr show dev "$TUN_NAME" >&2 || true
    dump_log
    exit 1
fi
echo "native-tun-pushed-address-ok"

# Only the test target goes through the TUN; the namespace's default route
# stays on the veth, so a failed tunnel cannot cut the CI agent's connection.
ip -n "$NS" route replace 1.1.1.1/32 dev "$TUN_NAME"
code=""
for _ in $(seq 1 20); do
    code=$(ip netns exec "$NS" curl --noproxy "*" --max-time 10 -sS \
        -o /dev/null -w '%{http_code}' http://1.1.1.1 || true)
    if [[ "$code" == "200" || "$code" == "204" || "$code" == "301" || "$code" == "302" ]]; then
        break
    fi
    sleep 1
done
if [[ "$code" != "200" && "$code" != "204" && "$code" != "301" && "$code" != "302" ]]; then
    echo "native-tun-probe-failed: $code" >&2
    ip -n "$NS" -s link show "$TUN_NAME" >&2 || true
    ip -n "$NS" route >&2 || true
    dump_log
    exit 1
fi

rx=$(ip -n "$NS" -s link show "$TUN_NAME" | awk '/RX:/{getline; print $2; exit}')
tx=$(ip -n "$NS" -s link show "$TUN_NAME" | awk '/TX:/{getline; print $2; exit}')
if [[ "${rx:-0}" -le 0 || "${tx:-0}" -le 0 ]]; then
    echo "native-tun-counters-empty: tx=$tx rx=$rx" >&2
    dump_log
    exit 1
fi
echo "native-tun-counters-ok (tx=$tx rx=$rx)"

echo "--- hot-restarting the native sidecar inside the live helper ---"
BEFORE_CONNECTED=$(grep -c 'OpenVPN connected on the helper-owned tun' "$LOG" || true)
BEFORE_NS_PIDS=$(ip netns pids "$NS")
rm -f "$WORK/native.control" "$WORK/native.ack"
# The app writes fresh credential/config files for every reconnect attempt;
# mirror that here because the old sidecar removes its own auth file on exit.
printf 'bamdad\novpn-secret\n' > "$AUTH_NEXT"
chmod 600 "$AUTH_NEXT"
chown "$RUN_UID:$RUN_GID" "$AUTH_NEXT"
{
    printf '%s\n' "$BIN" --native-tun --core "$CORE" \
        --control-file "$WORK/native.control" --control-ack "$WORK/native.ack" \
        --config "$WORK/client-native-host.ovpn" --auth-file "$AUTH_NEXT"
} > "$RESTART"
chmod 644 "$RESTART"
restarted=false
for _ in $(seq 1 90); do
    if ! kill -0 "$HELPER_PID" 2>/dev/null; then
        break
    fi
    NOW_CONNECTED=$(grep -c 'OpenVPN connected on the helper-owned tun' "$LOG" || true)
    if [[ "$NOW_CONNECTED" -gt "$BEFORE_CONNECTED" ]]; then
        restarted=true
        break
    fi
    sleep 1
done
if ! $restarted; then
    echo "native-tun-hot-restart-not-connected" >&2
    dump_log
    exit 1
fi
if ! kill -0 "$HELPER_PID" 2>/dev/null; then
    echo "native-tun-hot-restart-helper-exited" >&2
    dump_log
    exit 1
fi
for pid in $BEFORE_NS_PIDS; do
    [[ "$pid" == "$HELPER_PID" ]] && continue
    if kill -0 "$pid" 2>/dev/null; then
        echo "native-tun-hot-restart-old-process-survived: $pid" >&2
        ps -o pid,ppid,stat,command -p "$pid" >&2 || true
        dump_log
        exit 1
    fi
done
if [[ ! -e "$STATE" ]]; then
    echo "native-tun-hot-restart-state-missing" >&2
    dump_log
    exit 1
fi
if ! ip -n "$NS" -4 addr show dev "$TUN_NAME" | grep -q '10.8.0.2/24'; then
    echo "native-tun-hot-restart-address-lost" >&2
    ip -n "$NS" -4 addr show dev "$TUN_NAME" >&2 || true
    dump_log
    exit 1
fi
if ! ip -n "$NS" route | grep -Eq "^1\\.1\\.1\\.1(/32)? dev $TUN_NAME"; then
    echo "native-tun-hot-restart-route-lost" >&2
    ip -n "$NS" route >&2 || true
    dump_log
    exit 1
fi
code=""
for _ in $(seq 1 20); do
    code=$(ip netns exec "$NS" curl --noproxy "*" --max-time 10 -sS \
        -o /dev/null -w '%{http_code}' http://1.1.1.1 || true)
    if [[ "$code" == "200" || "$code" == "204" || "$code" == "301" || "$code" == "302" ]]; then
        break
    fi
    sleep 1
done
if [[ "$code" != "200" && "$code" != "204" && "$code" != "301" && "$code" != "302" ]]; then
    echo "native-tun-hot-restart-probe-failed: $code" >&2
    dump_log
    exit 1
fi
echo "native-tun-hot-restart-ok"

ip -n "$NS" route del 1.1.1.1/32 dev "$TUN_NAME" 2>/dev/null || true
stop_helper
wait "$HELPER_PID" 2>/dev/null || true
trap - EXIT

# The namespace's default route must be unchanged.
if ! ip -n "$NS" route show default | grep -q "via $HOST_IP dev veth-ns"; then
    echo "native-tun-route-not-restored" >&2
    ip -n "$NS" route >&2 || true
    exit 1
fi
if [[ -e "$STATE" ]]; then
    echo "native-tun-state-left-behind" >&2
    exit 1
fi

echo "openvpn-native-tun-ok (http $code)"
