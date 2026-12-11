#!/usr/bin/env bash
# Smoke-test the desktop OpenVPN sidecar against the local test server.
#
#   BAMDAD_OVPN_DIR=/tmp/bamdad-ovpn scripts/test-desktop-ovpn.sh <bin> <core>
set -euo pipefail

BIN="${1:?usage: test-desktop-ovpn.sh <bamdad-ovpn> <bamdad-ovpn-core>}"
CORE="${2:?usage: test-desktop-ovpn.sh <bamdad-ovpn> <bamdad-ovpn-core>}"
WORK="${BAMDAD_OVPN_DIR:-/tmp/bamdad-ovpn}"
SOCKS_PORT="${BAMDAD_OVPN_SOCKS_PORT:-18080}"
STATS_PORT="${BAMDAD_OVPN_STATS_PORT:-18081}"

sed -e 's|^remote .*|remote 127.0.0.1 1194|' \
    "$WORK/client.ovpn" > "$WORK/client-host.ovpn"

"$BIN" \
    --core "$CORE" \
    --config "$WORK/client-host.ovpn" \
    --auth-user bamdad \
    --auth-pass ovpn-secret \
    --socks-port "$SOCKS_PORT" \
    --stats-port "$STATS_PORT" \
    >"$WORK/sidecar.log" 2>&1 &
SIDECAR=$!
cleanup() {
    kill "$SIDECAR" 2>/dev/null || true
    wait "$SIDECAR" 2>/dev/null || true
}
trap cleanup EXIT

ready=false
for _ in $(seq 1 90); do
    if ! kill -0 "$SIDECAR" 2>/dev/null; then
        break
    fi
    if grep -q '^READY ' "$WORK/sidecar.log" 2>/dev/null; then
        ready=true
        break
    fi
    sleep 1
done
if ! $ready; then
    echo 'openvpn-sidecar-did-not-connect' >&2
    cat "$WORK/sidecar.log" >&2 || true
    exit 1
fi

code=""
for _ in $(seq 1 20); do
    code=$(curl --socks5-hostname "127.0.0.1:$SOCKS_PORT" \
        --max-time 10 -sS -o /dev/null -w '%{http_code}' https://example.com || true)
    if [[ "$code" == "200" || "$code" == "301" || "$code" == "302" ]]; then
        break
    fi
    sleep 2
done
if [[ "$code" != "200" && "$code" != "301" && "$code" != "302" ]]; then
    ip_code=$(curl --socks5 "127.0.0.1:$SOCKS_PORT" --max-time 10 -sS \
        -o /dev/null -w '%{http_code}' http://1.1.1.1 || true)
    echo "openvpn-sidecar-http-failed: host=$code ip=$ip_code" >&2
    cat "$WORK/sidecar.log" >&2 || true
    exit 1
fi

echo "openvpn-sidecar-ok (http $code)"
