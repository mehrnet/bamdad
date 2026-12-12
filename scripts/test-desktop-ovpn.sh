#!/usr/bin/env bash
# Smoke-test the desktop OpenVPN sidecar against the local test server.
#
#   BAMDAD_OVPN_DIR=/tmp/bamdad-ovpn scripts/test-desktop-ovpn.sh <bin> <core>
set -euo pipefail

BIN="${1:?usage: test-desktop-ovpn.sh <bamdad-ovpn> <bamdad-ovpn-core>}"
CORE="${2:?usage: test-desktop-ovpn.sh <bamdad-ovpn> <bamdad-ovpn-core>}"
WORK="${BAMDAD_OVPN_DIR:-/tmp/bamdad-ovpn}"
SOCKS_PORT="${BAMDAD_OVPN_SOCKS_PORT:-18080}"
HTTP_PORT="${BAMDAD_OVPN_HTTP_PORT:-18086}"
STATS_PORT="${BAMDAD_OVPN_STATS_PORT:-18081}"

sed -e 's|^remote .*|remote 127.0.0.1 1194|' \
    "$WORK/client.ovpn" > "$WORK/client-host.ovpn"
CONFIG="${BAMDAD_OVPN_CONFIG:-$WORK/client-host.ovpn}"
if [[ "${BAMDAD_OVPN_TCP:-0}" == "1" ]]; then
    sed -e 's|^remote .*|remote 127.0.0.1 443|' \
        "$WORK/client-tcp.ovpn" > "$WORK/client-tcp-host.ovpn"
    CONFIG="$WORK/client-tcp-host.ovpn"
fi
AUTH_FILE="$WORK/auth.txt"
printf 'bamdad\novpn-secret\n' > "$AUTH_FILE"
chmod 600 "$AUTH_FILE"

"$BIN" \
    --core "$CORE" \
    --config "$CONFIG" \
    --auth-file "$AUTH_FILE" \
    --socks-port "$SOCKS_PORT" \
    --http-port "$HTTP_PORT" \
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

# The system proxy uses the HTTP/mixed port. Exercise both CONNECT (HTTPS)
# and an absolute-form plain HTTP request.
proxy_code=""
for _ in $(seq 1 20); do
    proxy_code=$(curl --proxy "http://127.0.0.1:$HTTP_PORT" \
        --max-time 10 -sS -o /dev/null -w '%{http_code}' \
        https://1.1.1.1/cdn-cgi/trace || true)
    if [[ "$proxy_code" == "200" || "$proxy_code" == "204" || "$proxy_code" == "301" || "$proxy_code" == "302" ]]; then
        break
    fi
    sleep 1
done
if [[ "$proxy_code" != "200" && "$proxy_code" != "204" && "$proxy_code" != "301" && "$proxy_code" != "302" ]]; then
    echo "openvpn-sidecar-http-proxy-connect-failed: $proxy_code" >&2
    cat "$WORK/sidecar.log" >&2 || true
    exit 1
fi
plain_code=$(curl --proxy "http://127.0.0.1:$HTTP_PORT" --max-time 10 -sS \
    -o /dev/null -w '%{http_code}' http://1.1.1.1 || true)
if [[ "$plain_code" != "200" && "$plain_code" != "204" && "$plain_code" != "301" && "$plain_code" != "302" ]]; then
    echo "openvpn-sidecar-http-proxy-plain-failed: $plain_code" >&2
    cat "$WORK/sidecar.log" >&2 || true
    exit 1
fi

stats=$(curl -sS "http://127.0.0.1:$STATS_PORT/traffic" || true)
python3 - "$stats" <<'PYSTATS'
import json
import sys

try:
    data = json.loads(sys.argv[1])
except json.JSONDecodeError:
    raise SystemExit("openvpn-sidecar-stats-invalid: " + sys.argv[1])
up = int(data.get("up", 0))
down = int(data.get("down", 0))
if down <= 0 or up <= 0:
    raise SystemExit(f"openvpn-sidecar-stats-empty: up={up} down={down}")
if down <= up:
    raise SystemExit(f"openvpn-sidecar-stats-reversed: up={up} down={down}")
print(f"openvpn-sidecar-stats-ok (up={up} down={down})")
PYSTATS
sleep 1
stats2=$(curl -sS "http://127.0.0.1:$STATS_PORT/traffic" || true)
python3 - "$stats" "$stats2" <<'PYSTATS'
import json
import sys

first = json.loads(sys.argv[1])
second = json.loads(sys.argv[2])
if int(second.get("up", 0)) > int(first.get("up", 0)):
    raise SystemExit("openvpn-sidecar-stats-cumulative: " + sys.argv[2])
if int(second.get("down", 0)) > int(first.get("down", 0)):
    raise SystemExit("openvpn-sidecar-stats-cumulative: " + sys.argv[2])
print(f"openvpn-sidecar-stats-delta-ok (second={second})")
PYSTATS

echo "openvpn-sidecar-ok (http $code)"
