#!/usr/bin/env bash
# End-to-end check for the desktop tunnel: a network namespace gets a fake
# "internet" on a veth pair, a real SOCKS core runs inside it, and the helper
# brings up the tun with tun2socks feeding that core. curl then has to reach a
# host HTTP server through the tunnel, and stopping the helper must restore the
# original routing.
#
# Requires root (sudo), Linux, and:
#   - target/debug/bamdad-tun-helper
#   - a tun2socks binary (BAMDAD_TUN2SOCKS, default target/debug/bamdad-tun2socks)
#   - a sing-box binary (SINGBOX, default from PATH or target/debug/sing-box)
set -euo pipefail

NS=bamdad-tun-e2e
HOST_IP=10.200.0.1
NS_IP=10.200.0.2
SERVICE_IP=192.0.2.1
TARGET_IP=198.51.100.1
DNS_IP=203.0.113.53
PORT=18080
SOCKS_PORT=11080
WORK=/tmp/bamdad-desktop-tunnel
HELPER=${HELPER:-$PWD/target/debug/bamdad-tun-helper}
TUN2SOCKS=${BAMDAD_TUN2SOCKS:-$PWD/target/debug/bamdad-tun2socks}
SINGBOX=${SINGBOX:-$(command -v sing-box || echo "$PWD/target/debug/sing-box")}
MARKER=bamdad-tunnel-marker

for binary in "$HELPER" "$TUN2SOCKS" "$SINGBOX"; do
    [ -x "$binary" ] || {
        echo "missing binary: $binary" >&2
        exit 1
    }
done

cleanup() {
    sudo ip netns pids "$NS" 2>/dev/null | xargs -r sudo kill 2>/dev/null || true
    sudo ip netns del "$NS" 2>/dev/null || true
    [ -n "${HTTP_PID:-}" ] && kill "$HTTP_PID" 2>/dev/null || true
    if [ -f "$WORK/dns.pid" ]; then
        sudo kill "$(cat "$WORK/dns.pid")" 2>/dev/null || true
    fi
    sudo rm -rf "$WORK"
}
trap cleanup EXIT

rm -rf "$WORK"
mkdir -p "$WORK"
echo "$MARKER" > "$WORK/index.html"

sudo ip netns del "$NS" 2>/dev/null || true
sudo ip netns add "$NS"

echo '--- wiring the fake internet ---'
sudo ip link add veth-host type veth peer name veth-ns
sudo ip link set veth-ns netns "$NS"
sudo ip addr add "$HOST_IP/24" dev veth-host
# The HTTP server lives on an address that is *not* on the namespace's
# connected subnet, so reaching it requires the tunnel. SERVICE_IP is only
# the helper bypass route; TARGET_IP is deliberately routed through the TUN.
sudo ip addr add "$SERVICE_IP/32" dev veth-host
sudo ip addr add "$TARGET_IP/32" dev veth-host
sudo ip addr add "$DNS_IP/32" dev veth-host
sudo ip link set veth-host up
sudo ip -n "$NS" link set lo up
sudo ip -n "$NS" addr add "$NS_IP/24" dev veth-ns
sudo ip -n "$NS" link set veth-ns up
sudo ip -n "$NS" route add default via "$HOST_IP" dev veth-ns

(cd "$WORK" && python3 -m http.server "$PORT" --bind "$TARGET_IP" >"$WORK/http.log" 2>&1) &
HTTP_PID=$!

cat > "$WORK/dns_server.py" <<'PYDNS'
import socket
import struct
import sys
import threading

bind_ip, answer_ip = sys.argv[1], sys.argv[2]
answer = socket.inet_aton(answer_ip)

def response(query):
    if len(query) < 12:
        return b""
    index = 12
    try:
        while query[index] != 0:
            if query[index] & 0xC0:
                index += 2
                break
            index += 1 + query[index]
        else:
            index += 1
        index += 4
    except IndexError:
        return b""
    question = query[12:index]
    header = query[:2] + b"\x81\x80" + struct.pack("!HHHH", 1, 1, 0, 0)
    return header + question + b"\xc0\x0c" + struct.pack("!HHIH", 1, 1, 60, 4) + answer

def serve_tcp(client):
    try:
        while True:
            header = b""
            while len(header) < 2:
                chunk = client.recv(2 - len(header))
                if not chunk:
                    return
                header += chunk
            length = struct.unpack("!H", header)[0]
            if length == 0:
                return
            data = b""
            while len(data) < length:
                chunk = client.recv(length - len(data))
                if not chunk:
                    return
                data += chunk
            reply = response(data)
            if not reply:
                return
            client.sendall(struct.pack("!H", len(reply)) + reply)
    finally:
        client.close()

def tcp_server():
    server = socket.socket()
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind((bind_ip, 53))
    server.listen(16)
    while True:
        client, _ = server.accept()
        threading.Thread(target=serve_tcp, args=(client,), daemon=True).start()

threading.Thread(target=tcp_server, daemon=True).start()
udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
udp.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
udp.bind((bind_ip, 53))
while True:
    data, peer = udp.recvfrom(65535)
    reply = response(data)
    if reply:
        udp.sendto(reply, peer)
PYDNS
sudo bash -c "python3 '$WORK/dns_server.py' '$DNS_IP' '$TARGET_IP' >'$WORK/dns.log' 2>&1 & echo \$! > '$WORK/dns.pid'"
sleep 1
curl --noproxy "*" -fsS "http://$TARGET_IP:$PORT/index.html" | grep -q "$MARKER" || {
    echo 'http-server-not-reachable'
    exit 1
}
sudo kill -0 "$(cat "$WORK/dns.pid")" 2>/dev/null || {
    echo 'dns-server-did-not-start'
    cat "$WORK/dns.log" || true
    exit 1
}

echo '--- starting the SOCKS core inside the namespace ---'
cat > "$WORK/singbox.json" <<EOF
{
  "log": { "level": "warn" },
  "inbounds": [
    { "type": "socks", "listen": "127.0.0.1", "listen_port": $SOCKS_PORT }
  ],
  "outbounds": [
    { "type": "direct", "tag": "direct", "bind_interface": "veth-ns" }
  ],
  "dns": {
    "servers": [
      { "type": "tcp", "tag": "dns-1", "server": "127.0.0.1", "server_port": 15353 }
    ]
  },
  "route": {
    "rules": [
      { "port": 53, "action": "hijack-dns" }
    ],
    "final": "direct",
    "default_domain_resolver": "dns-1"
  }
}
EOF
sudo bash -c "ip netns exec '$NS' '$SINGBOX' run -c '$WORK/singbox.json' >'$WORK/singbox.log' 2>&1 & echo \$! > '$WORK/singbox.pid'"
sleep 2
sudo kill -0 "$(cat "$WORK/singbox.pid")" 2>/dev/null || {
    echo 'socks-core-did-not-start'
    sudo cat "$WORK/singbox.log" || true
    exit 1
}

echo '--- starting the helper with tun2socks ---'
printf 'nameserver 10.200.0.1\n' > "$WORK/resolv.conf"
chmod 644 "$WORK/resolv.conf"
sudo bash -c "ip netns exec '$NS' '$HELPER' up --name bamdad0 --address 10.255.0.1/24 \
    --mtu 1400 --state '$WORK/tun.state' --dns '$DNS_IP' --dns-method file \
    --dns-relay-port 15353 --relay-dns '$DNS_IP' \
    --resolv-conf '$WORK/resolv.conf' --default --bypass '$SERVICE_IP/32' \
    --exec '$TUN2SOCKS' \
    --device fd://3 --proxy socks5://127.0.0.1:$SOCKS_PORT --loglevel warn \
    >'$WORK/helper.log' 2>&1 & echo \$! > '$WORK/helper.pid'"
for _ in $(seq 1 100); do
    grep -q '^ready' "$WORK/helper.log" 2>/dev/null && break
    sleep 0.1
done
grep -q '^ready' "$WORK/helper.log" || {
    echo 'helper-did-not-start'
    sudo cat "$WORK/helper.log" || true
    exit 1
}

echo '--- IPv6 goes into the tunnel too ---'
if sudo ip -n "$NS" -6 addr show bamdad0 2>/dev/null | grep -q 'fd00::1'; then
    sudo ip -n "$NS" -6 route > "$WORK/routes6.txt"
    cat "$WORK/routes6.txt"
    grep -q '^default dev bamdad0' "$WORK/routes6.txt" || {
        echo 'ipv6-default-not-on-tun'
        exit 1
    }
    echo 'desktop-tunnel-ipv6-ok'
else
    echo 'desktop-tunnel-ipv6-skipped'
fi

echo '--- DNS points at the tunnel ---'
grep -q "nameserver $DNS_IP" "$WORK/resolv.conf" || {
    echo 'resolv-conf-not-updated'
    cat "$WORK/resolv.conf" || true
    exit 1
}
[ -f "$WORK/resolv.conf.bamdad-backup" ] || {
    echo 'resolv-conf-backup-missing'
    exit 1
}
echo 'desktop-tunnel-dns-ok'

echo '--- traffic through the tunnel ---'
[ -n "$(sudo ip -n "$NS" route | awk '$1 == "default" && /dev veth-ns/ && /metric 60000/' )" ] || {
    echo 'physical-relay-default-route-missing'
    sudo ip -n "$NS" route || true
    exit 1
}
ok=false
for _ in $(seq 1 20); do
    if sudo ip netns exec "$NS" curl --noproxy "*" -fsS --max-time 5 \
        "http://$TARGET_IP:$PORT/index.html" >"$WORK/curl.txt" 2>"$WORK/curl.err"; then
        ok=true
        break
    fi
    sleep 1
done
if ! $ok; then
    echo 'tunnel-traffic-failed'
    sudo cat "$WORK/curl.err" || true
    sudo cat "$WORK/helper.log" || true
    sudo ip -n "$NS" route || true
    exit 1
fi
grep -q "$MARKER" "$WORK/curl.txt" || {
    echo 'tunnel-returned-wrong-content'
    exit 1
}
echo 'desktop-tunnel-traffic-ok'

echo '--- system DNS resolves through the tunnel and relay ---'
dns_ok=false
for _ in $(seq 1 20); do
    if sudo ip netns exec "$NS" python3 - "$DNS_IP" "$TARGET_IP" <<'PYQUERY'
import socket
import sys

server = sys.argv[1]
target = socket.inet_aton(sys.argv[2])
query = (
    b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00"
    b"\x07example\x04test\x00\x00\x01\x00\x01"
)
sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
sock.settimeout(3)
sock.sendto(query, (server, 53))
reply, _ = sock.recvfrom(2048)
if len(reply) < 12 or reply[:2] != b"\x12\x34" or target not in reply:
    raise SystemExit(1)
PYQUERY
    then
        dns_ok=true
        break
    fi
    sleep 1
done
if ! $dns_ok; then
    echo 'tunnel-dns-failed'
    sudo ip -n "$NS" route || true
    sudo cat "$WORK/helper.log" || true
    cat "$WORK/dns.log" || true
    exit 1
fi
echo 'desktop-tunnel-dns-resolution-ok'

echo '--- stopping restores routing ---'
sudo kill -TERM "$(cat "$WORK/helper.pid")"
for _ in $(seq 1 50); do
    sudo kill -0 "$(cat "$WORK/helper.pid")" 2>/dev/null || break
    sleep 0.1
done
ROUTES=$(sudo ip -n "$NS" route)
echo "$ROUTES"
grep -q "default via $HOST_IP dev veth-ns" <<<"$ROUTES" || {
    echo 'default-route-not-restored'
    exit 1
}
if grep -q 'metric 60000' <<<"$ROUTES"; then
    echo 'physical-relay-default-route-left-behind'
    echo "$ROUTES"
    exit 1
fi
sudo ip -n "$NS" link show bamdad0 >/dev/null 2>&1 && {
    echo 'tun-device-still-present'
    exit 1
}
grep -q 'nameserver 10.200.0.1' "$WORK/resolv.conf" || {
    echo 'resolv-conf-not-restored'
    cat "$WORK/resolv.conf" || true
    exit 1
}
[ -f "$WORK/resolv.conf.bamdad-backup" ] && {
    echo 'resolv-conf-backup-left-behind'
    exit 1
}
echo 'desktop-tunnel-dns-restored' 
echo 'desktop-tunnel-restored'
echo '--- parent death tears the tunnel down ---'
sudo bash -c "sleep 300 & echo \$! > '$WORK/app.pid'"
APP_PID=$(cat "$WORK/app.pid")
sudo bash -c "ip netns exec '$NS' '$HELPER' up --name bamdad0 --address 10.255.0.1/24 \
    --mtu 1400 --state '$WORK/tun2.state' --parent-pid '$APP_PID' \
    --dns 1.1.1.1 --dns-method file --resolv-conf '$WORK/resolv.conf' \
    >'$WORK/helper2.log' 2>&1 & echo \$! > '$WORK/helper2.pid'"
for _ in $(seq 1 100); do
    grep -q '^ready' "$WORK/helper2.log" 2>/dev/null && break
    sleep 0.1
done
grep -q '^ready' "$WORK/helper2.log" || {
    echo 'helper-did-not-start-second-run'
    sudo cat "$WORK/helper2.log" || true
    exit 1
}
sudo kill -KILL "$APP_PID"
for _ in $(seq 1 100); do
    sudo kill -0 "$(cat "$WORK/helper2.pid")" 2>/dev/null || break
    sleep 0.1
done
if sudo kill -0 "$(cat "$WORK/helper2.pid")" 2>/dev/null; then
    echo 'helper-survived-parent-death'
    exit 1
fi
grep -q 'default via 10.200.0.1 dev veth-ns' <<<"$(sudo ip -n "$NS" route)" || {
    echo 'routes-not-restored-after-parent-death'
    exit 1
}
[ -f "$WORK/tun2.state" ] && {
    echo 'state-file-left-after-parent-death'
    exit 1
}
grep -q 'nameserver 10.200.0.1' "$WORK/resolv.conf" || {
    echo 'dns-not-restored-after-parent-death'
    exit 1
}
echo 'desktop-tunnel-parent-death-ok'

echo '--- split tunnelling: only the listed prefix ---'
echo 'nameserver 10.200.0.1' | sudo tee "$WORK/resolv.conf" >/dev/null
sudo chmod 644 "$WORK/resolv.conf"
sudo bash -c "ip netns exec '$NS' '$HELPER' up --name bamdad0 --address 10.255.0.1/24 \
    --mtu 1400 --state '$WORK/tun3.state' --route 198.51.100.0/24 \
    --route6 2001:db8::/32 \
    --dns 1.1.1.1 --dns-method file --resolv-conf '$WORK/resolv.conf' \
    >'$WORK/helper3.log' 2>&1 & echo \$! > '$WORK/helper3.pid'"
for _ in $(seq 1 100); do
    grep -q '^ready' "$WORK/helper3.log" 2>/dev/null && break
    sleep 0.1
done
grep -q '^ready' "$WORK/helper3.log" || {
    echo 'helper-did-not-start-split-run'
    sudo cat "$WORK/helper3.log" || true
    exit 1
}
SPLIT_ROUTES=$(sudo ip -n "$NS" route)
echo "$SPLIT_ROUTES"
grep -q '^198.51.100.0/24 dev bamdad0' <<<"$SPLIT_ROUTES" || {
    echo 'split-route-missing'
    exit 1
}
grep -q "default via $HOST_IP dev veth-ns" <<<"$SPLIT_ROUTES" || {
    echo 'default-route-changed-in-split-mode'
    exit 1
}
grep -q 'nameserver 10.200.0.1' "$WORK/resolv.conf" || {
    echo 'dns-changed-in-split-mode'
    exit 1
}
grep -q 'route=198.51.100.0/24' "$WORK/tun3.state" || {
    echo 'split-state-missing'
    exit 1
}
if sudo ip -n "$NS" -6 route | grep -q '^default dev bamdad0'; then
    echo 'ipv6-default-added-in-split-mode'
    exit 1
fi
sudo ip -n "$NS" -6 route | grep -q '2001:db8::/32 dev bamdad0' || {
    echo 'ipv6-split-route-missing'
    sudo ip -n "$NS" -6 route || true
    exit 1
}
sudo ip -n "$NS" -6 addr show dev bamdad0 | grep -q 'fd00::1' || {
    echo 'ipv6-split-address-missing'
    sudo ip -n "$NS" -6 addr show dev bamdad0 || true
    exit 1
}
echo 'desktop-tunnel-split-ipv6-ok'
echo 'desktop-tunnel-split-ok'

sudo kill -TERM "$(cat "$WORK/helper3.pid")"
for _ in $(seq 1 100); do
    sudo kill -0 "$(cat "$WORK/helper3.pid")" 2>/dev/null || break
    sleep 0.1
done
SPLIT_ROUTES=$(sudo ip -n "$NS" route)
grep -q '198.51.100.0/24' <<<"$SPLIT_ROUTES" && {
    echo 'split-route-not-removed'
    exit 1
}
grep -q "default via $HOST_IP dev veth-ns" <<<"$SPLIT_ROUTES" || {
    echo 'default-route-not-intact'
    exit 1
}
echo 'desktop-tunnel-split-restored'

echo 'desktop-tunnel-ok'
