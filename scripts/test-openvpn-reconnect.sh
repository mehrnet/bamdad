#!/usr/bin/env bash
# Reconnect smoke: connect the sidecar, restart the OpenVPN server with a
# different tunnel subnet, and verify the userspace netstack is rebuilt and
# carries traffic again.
#
#   BAMDAD_OVPN_DIR=/tmp/bamdad-ovpn scripts/test-openvpn-reconnect.sh \
#     dist/bamdad-ovpn dist/bamdad-ovpn-core
set -euo pipefail

BIN="${1:?usage: test-openvpn-reconnect.sh <bamdad-ovpn> <bamdad-ovpn-core>}"
CORE="${2:?usage: test-openvpn-reconnect.sh <bamdad-ovpn> <bamdad-ovpn-core>}"
WORK="${BAMDAD_OVPN_DIR:-/tmp/bamdad-ovpn}"
SOCKS_PORT="${BAMDAD_OVPN_SOCKS_PORT:-18084}"
STATS_PORT="${BAMDAD_OVPN_STATS_PORT:-18085}"
NEW_SUBNET="${BAMDAD_OVPN_NEW_SUBNET:-10.11.0.0}"
NEW_TUN="${BAMDAD_OVPN_NEW_TUN:-tun2}"

sed -e 's|^remote .*|remote 127.0.0.1 1194|' \
    "$WORK/client.ovpn" > "$WORK/client-reconnect.ovpn"
AUTH="$WORK/reconnect-auth.txt"
printf 'bamdad\novpn-secret\n' > "$AUTH"
chmod 600 "$AUTH"

"$BIN" --core "$CORE" --config "$WORK/client-reconnect.ovpn" \
    --auth-file "$AUTH" --socks-port "$SOCKS_PORT" --stats-port "$STATS_PORT" \
    >"$WORK/reconnect-sidecar.log" 2>&1 &
SIDECAR=$!
cleanup() {
    kill "$SIDECAR" 2>/dev/null || true
    wait "$SIDECAR" 2>/dev/null || true
}
trap cleanup EXIT

wait_ready() {
    for _ in $(seq 1 90); do
        if ! kill -0 "$SIDECAR" 2>/dev/null; then
            return 1
        fi
        if grep -q '^READY ' "$WORK/reconnect-sidecar.log" 2>/dev/null; then
            return 0
        fi
        sleep 1
    done
    return 1
}

probe() {
    local code
    for _ in $(seq 1 30); do
        code=$(curl --socks5 "127.0.0.1:$SOCKS_PORT" --max-time 10 -sS \
            -o /dev/null -w '%{http_code}' http://1.1.1.1 || true)
        if [[ "$code" == "200" || "$code" == "204" || "$code" == "301" || "$code" == "302" ]]; then
            return 0
        fi
        sleep 1
    done
    return 1
}

if ! wait_ready; then
    echo "reconnect-sidecar-not-ready" >&2
    cat "$WORK/reconnect-sidecar.log" >&2 || true
    exit 1
fi
if ! probe; then
    echo "reconnect-initial-probe-failed" >&2
    cat "$WORK/reconnect-sidecar.log" >&2 || true
    exit 1
fi
echo "reconnect-initial-ok"

# Restart the UDP server on a different tunnel subnet. The client's keepalive
# notices the drop and reconnects; the new pushed address must rebuild the
# Go netstack rather than reusing the old one.
sudo kill "$(cat "$WORK/server.pid")" 2>/dev/null || true
sleep 2
PKI="$WORK/easy-rsa/pki"
sed -e "s/^dev tun.*/dev $NEW_TUN/" \
    -e "s#^server .*#server $NEW_SUBNET 255.255.255.0#" \
    "$WORK/server.conf" > "$WORK/server-reconnect.conf"
sudo iptables -C FORWARD -s "$NEW_SUBNET/24" -j ACCEPT 2>/dev/null \
    || sudo iptables -I FORWARD -s "$NEW_SUBNET/24" -j ACCEPT
sudo iptables -C FORWARD -d "$NEW_SUBNET/24" -j ACCEPT 2>/dev/null \
    || sudo iptables -I FORWARD -d "$NEW_SUBNET/24" -j ACCEPT
sudo iptables -t nat -C POSTROUTING -s "$NEW_SUBNET/24" -j MASQUERADE 2>/dev/null \
    || sudo iptables -t nat -A POSTROUTING -s "$NEW_SUBNET/24" -j MASQUERADE
sudo openvpn --config "$WORK/server-reconnect.conf" --daemon \
    --log "$WORK/server-reconnect.log" --writepid "$WORK/server-reconnect.pid"

server_ready=false
for _ in $(seq 1 60); do
    if sudo grep -q 'Initialization Sequence Completed' "$WORK/server-reconnect.log" 2>/dev/null; then
        server_ready=true
        break
    fi
    sleep 1
done
if ! $server_ready; then
    echo "reconnect-server-not-ready" >&2
    sudo cat "$WORK/server-reconnect.log" >&2 || true
    exit 1
fi

# The new subnet's first host is the server; the client must receive an
# address in it (for example 10.11.0.6).
rebuilt=false
for _ in $(seq 1 120); do
    if grep -Eq "addresses=\\[${NEW_SUBNET%\.0}\.[0-9]+" "$WORK/reconnect-sidecar.log"; then
        rebuilt=true
        break
    fi
    if ! kill -0 "$SIDECAR" 2>/dev/null; then
        break
    fi
    sleep 1
done
if ! $rebuilt; then
    echo "reconnect-netstack-not-rebuilt" >&2
    cat "$WORK/reconnect-sidecar.log" >&2 || true
    exit 1
fi

if ! probe; then
    echo "reconnect-post-probe-failed" >&2
    cat "$WORK/reconnect-sidecar.log" >&2 || true
    exit 1
fi
echo "reconnect-netstack-rebuilt-ok"
