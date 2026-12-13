#!/usr/bin/env bash
# End-to-end check for the desktop WireGuard/AmneziaWG sidecar.
#
#   scripts/test-desktop-wg.sh <bamdad-wg> [client.conf]
#
# The client config from scripts/wireguard-test-server.sh targets the Android
# emulator host alias (10.0.2.2); on the runner the test server is localhost.
set -euo pipefail

BIN="${1:?usage: test-desktop-wg.sh <bamdad-wg> [client.conf]}"
CONF="${2:-${BAMDAD_WG_CLIENT_CONF:-/tmp/bamdad-wg/client.conf}}"
[[ -x "$BIN" ]] || { echo "sidecar not executable: $BIN" >&2; exit 1; }
[[ -f "$CONF" ]] || { echo "client config not found: $CONF" >&2; exit 1; }

WORK=$(mktemp -d)
LOG="$WORK/sidecar.log"
HTTP_PORT="${BAMDAD_WG_HTTP_PORT:-18090}"
DESKTOP_CONF="$WORK/client.conf"
sed -e 's/^Endpoint = 10\.0\.2\.2:/Endpoint = 127.0.0.1:/' "$CONF" > "$DESKTOP_CONF"
trap 'rm -rf "$WORK"; kill "$PID" ${ECHO_PID:-} 2>/dev/null || true' EXIT

"$BIN" --config "$DESKTOP_CONF" --socks-port 0 --http-port "$HTTP_PORT" \
    --stats-port 0 > "$LOG" 2>&1 &
PID=$!

SOCKS=""
STATS=""
for _ in $(seq 1 100); do
    SOCKS=$(sed -n 's/^READY //p' "$LOG" | head -1)
    STATS=$(sed -n 's/^STATS //p' "$LOG" | head -1)
    [[ -n "$SOCKS" && -n "$STATS" ]] && break
    if ! kill -0 "$PID" 2>/dev/null; then
        echo 'sidecar exited early' >&2
        cat "$LOG" >&2
        exit 1
    fi
    sleep 0.1
done
[[ -n "$SOCKS" && -n "$STATS" ]] || {
    echo 'sidecar did not become ready' >&2
    cat "$LOG" >&2
    exit 1
}

CODE=$(curl --socks5-hostname "127.0.0.1:$SOCKS" -fsS -o /dev/null -w '%{http_code}' \
    --max-time 15 https://www.gstatic.com/generate_204)
[[ "$CODE" == "204" ]] || {
    echo "desktop-wg-http-failed: $CODE" >&2
    cat "$LOG" >&2
    exit 1
}

# The mixed HTTP proxy is what the Windows system proxy and the macOS/Linux
# web proxy settings point at.
PROXY_CODE=$(curl --proxy "http://127.0.0.1:$HTTP_PORT" -fsS -o /dev/null \
    -w '%{http_code}' --max-time 15 https://www.gstatic.com/generate_204 || true)
[[ "$PROXY_CODE" == "204" ]] || {
    echo "desktop-wg-proxy-http-failed: $PROXY_CODE" >&2
    cat "$LOG" >&2
    exit 1
}

stats=$(curl -fsS --max-time 5 "http://127.0.0.1:$STATS/traffic" || true)
python3 - "$stats" <<'PYSTATS'
import json
import sys

try:
    data = json.loads(sys.argv[1])
except json.JSONDecodeError:
    raise SystemExit("desktop-wg-stats-invalid: " + sys.argv[1])
up = int(data.get("up", 0))
down = int(data.get("down", 0))
if down <= 0 or up <= 0:
    raise SystemExit(f"desktop-wg-stats-empty: up={up} down={down}")
if down <= up:
    raise SystemExit(f"desktop-wg-stats-reversed: up={up} down={down}")
print(f"desktop-wg-stats-ok (up={up} down={down})")
PYSTATS
sleep 1
stats2=$(curl -fsS --max-time 5 "http://127.0.0.1:$STATS/traffic" || true)
python3 - "$stats" "$stats2" <<'PYSTATS'
import json
import sys

first = json.loads(sys.argv[1])
second = json.loads(sys.argv[2])
if int(second.get("up", 0)) >= int(first.get("up", 0)) and int(first.get("up", 0)) > 0:
    raise SystemExit(f"desktop-wg-stats-cumulative: first={first} second={second}")
PYSTATS

# A UDP echo server on the test server's tunnel address proves SOCKS5 UDP
# ASSOCIATE works through the userspace netstack without depending on internet
# UDP being reachable from the runner.
python3 - <<'PY' &
import socket
sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
sock.bind(("0.0.0.0", 9999))
while True:
    data, addr = sock.recvfrom(2048)
    sock.sendto(data, addr)
PY
ECHO_PID=$!
sleep 0.2

python3 - "$SOCKS" <<'PY'
import socket
import struct
import sys

port = int(sys.argv[1])
tcp = socket.create_connection(("127.0.0.1", port), timeout=10)
tcp.sendall(b"\x05\x01\x00")
assert tcp.recv(2) == b"\x05\x00"
tcp.sendall(b"\x05\x03\x00\x01\x00\x00\x00\x00\x00\x00")
reply = tcp.recv(22)
assert reply[0:2] == b"\x05\x00", reply
atyp = reply[3]
if atyp == 1:
    host = socket.inet_ntoa(reply[4:8])
    relay = struct.unpack("!H", reply[8:10])[0]
elif atyp == 4:
    host = socket.inet_ntop(socket.AF_INET6, reply[4:20])
    relay = struct.unpack("!H", reply[20:22])[0]
else:
    raise SystemExit(f"unexpected atyp {atyp}")

udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
udp.settimeout(10)
payload = b"bamdad-udp"
packet = b"\x00\x00\x00\x01" + socket.inet_aton("10.66.66.1") + struct.pack("!H", 9999) + payload
udp.sendto(packet, (host, relay))
data, _ = udp.recvfrom(2048)
if data[0:3] != b"\x00\x00\x00" or data[3] != 1:
    raise SystemExit("bad UDP reply header")
if data[10:] != payload:
    raise SystemExit("UDP payload mismatch")
print("desktop-wg-udp-ok")
tcp.close()
PY

kill "$ECHO_PID" 2>/dev/null || true

echo "desktop-wg-ok socks=$SOCKS http=$CODE proxy-http=$PROXY_CODE stats=$STATS"
