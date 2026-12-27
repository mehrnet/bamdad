#!/usr/bin/env bash
# Exercises the macOS desktop helper without touching the runner's default
# route: it creates a utun, sends a TEST-NET prefix into it, then stops and
# asserts the route and device are gone. Uses sudo (utun creation is
# unprivileged, but ifconfig and route are not).
set -euo pipefail

HELPER=${HELPER:-$PWD/target/debug/bamdad-tun-helper}
WORK=/tmp/bamdad-tun-macos
STATE="$WORK/state"
LOG="$WORK/helper.log"
PIDFILE="$WORK/helper.pid"
CONTROL="$WORK/helper.control"
ACK="$WORK/helper.ack"
RESTART="$WORK/helper.restart"
TEST_NET=203.0.113.0/24

[ -x "$HELPER" ] || {
    echo "helper not found: $HELPER" >&2
    exit 1
}

rm -rf "$WORK"
mkdir -p "$WORK"

cleanup() {
    [ -f "$PIDFILE" ] && sudo kill -TERM "$(cat "$PIDFILE")" 2>/dev/null || true
    sudo rm -rf "$WORK"
}
trap cleanup EXIT

echo '--- starting the helper ---'
sudo bash -c "'$HELPER' up --address 10.255.0.1/24 \
    --address6 fd00::1/64 --route '$TEST_NET' --route6 2001:db8::/32 \
    --state '$STATE' --control-file '$CONTROL' --control-ack '$ACK' \
    --restart-file '$RESTART' --raw-tun --exec /bin/sleep 300 \
    >'$LOG' 2>&1 & echo \$! > '$PIDFILE'"
for _ in $(seq 1 100); do
    grep -q '^ready' "$LOG" 2>/dev/null && break
    sleep 0.1
done
if ! grep -q '^ready' "$LOG"; then
    echo 'helper-did-not-start'
    sudo cat "$LOG" || true
    exit 1
fi
DEVICE=$(awk '/^ready/ { print $2 }' "$LOG")
[ -n "$DEVICE" ] || {
    echo 'helper-did-not-report-a-device'
    exit 1
}
echo "device: $DEVICE"

ifconfig "$DEVICE" | grep -q '10.255.0.1' || {
    echo 'tun-address-missing'
    ifconfig "$DEVICE" || true
    exit 1
}
netstat -rn -f inet | grep -q '203.0.113' || {
    echo 'route-missing'
    netstat -rn -f inet | head -20
    exit 1
}
grep -q "route=$TEST_NET" "$STATE" || {
    echo 'state-file-incomplete'
    exit 1
}
grep -qE '^pid=[0-9]+' "$STATE" || {
    echo 'state-file-has-no-pid'
    exit 1
}
ifconfig "$DEVICE" inet6 | grep -q 'fd00::1' || {
    echo 'tun-ipv6-address-missing'
    ifconfig "$DEVICE" || true
    exit 1
}
netstat -rn -f inet6 | grep -q '2001:db8' || {
    echo 'ipv6-route-missing'
    netstat -rn -f inet6 | head -20
    exit 1
}
grep -q 'route=2001:db8::/32' "$STATE" || {
    echo 'state-file-has-no-ipv6-route'
    cat "$STATE" || true
    exit 1
}
echo 'macos-helper-up-ok'
echo 'macos-helper-ipv6-ok'

echo '--- dual-stack address control ---'
printf 'replace-addr 10.8.0.2/24 10.8.0.1\nreplace-addr fd00::2/64 fd00::1\n' \
    | sudo tee "$CONTROL" >/dev/null
sudo rm -f "$ACK"
for _ in $(seq 1 80); do
    [ "$(sudo cat "$ACK" 2>/dev/null || true)" = "ok" ] && break
    sleep 0.1
done
if [ "$(sudo cat "$ACK" 2>/dev/null || true)" != "ok" ]; then
    echo 'macos-dual-stack-ack-missing'
    sudo cat "$LOG" || true
    exit 1
fi
ifconfig "$DEVICE" | grep -q '10.8.0.2' || {
    echo 'macos-dual-stack-ipv4-missing'
    ifconfig "$DEVICE" || true
    exit 1
}
ifconfig "$DEVICE" inet6 | grep -q 'fd00::2' || {
    echo 'macos-dual-stack-ipv6-missing'
    ifconfig "$DEVICE" || true
    exit 1
}
echo 'macos-helper-dual-stack-ok'

echo '--- live split bypass update refreshes state ---'
printf 'bypass 203.0.113.9/32\n' | sudo tee "$CONTROL" >/dev/null
sudo rm -f "$ACK"
for _ in $(seq 1 80); do
    [ "$(sudo cat "$ACK" 2>/dev/null || true)" = "ok" ] && break
    sleep 0.1
done
if [ "$(sudo cat "$ACK" 2>/dev/null || true)" != "ok" ]; then
    echo 'macos-split-bypass-ack-missing'
    sudo cat "$LOG" || true
    exit 1
fi
python3 - "$STATE" <<'PY'
import ipaddress
import sys
routes = []
with open(sys.argv[1]) as handle:
    for line in handle:
        line = line.strip()
        if line.startswith("route="):
            routes.append(ipaddress.ip_network(line[len("route="):], strict=False))
if not routes:
    raise SystemExit("macos split state has no routes")
if any(ipaddress.ip_address("203.0.113.9") in route for route in routes):
    raise SystemExit(f"macos split state still covers bypass: {routes}")
if not any(ipaddress.ip_address("203.0.113.20") in route for route in routes):
    raise SystemExit(f"macos split state lost remaining route: {routes}")
if not any(ipaddress.ip_address("2001:db8::5") in route for route in routes):
    raise SystemExit(f"macos split state lost IPv6 route: {routes}")
PY
echo 'macos-helper-split-bypass-ok'

echo '--- hot payload restart preserves tunnel state ---'
printf '/bin/sh\n-c\necho macos-payload-restarted; exec sleep 300\n' \
    | sudo tee "$RESTART" >/dev/null
for _ in $(seq 1 100); do
    grep -q 'macos-payload-restarted' "$LOG" 2>/dev/null && break
    sleep 0.1
done
if ! grep -q 'macos-payload-restarted' "$LOG"; then
    echo 'macos-hot-restart-payload-missing'
    sudo cat "$LOG" || true
    exit 1
fi
sudo kill -0 "$(cat "$PIDFILE")" 2>/dev/null || {
    echo 'macos-hot-restart-helper-exited'
    sudo cat "$LOG" || true
    exit 1
}
test -f "$STATE" || {
    echo 'macos-hot-restart-state-missing'
    exit 1
}
ifconfig "$DEVICE" | grep -q '10.8.0.2' || {
    echo 'macos-hot-restart-ipv4-address-lost'
    ifconfig "$DEVICE" || true
    exit 1
}
ifconfig "$DEVICE" inet6 | grep -q 'fd00::2' || {
    echo 'macos-hot-restart-ipv6-address-lost'
    ifconfig "$DEVICE" || true
    exit 1
}
netstat -rn -f inet | grep -q '203.0.113' || {
    echo 'macos-hot-restart-route-lost'
    exit 1
}
netstat -rn -f inet6 | grep -q '2001:db8' || {
    echo 'macos-hot-restart-ipv6-route-lost'
    exit 1
}
echo 'macos-helper-hot-restart-ok'

echo '--- stopping the helper ---'
sudo kill -TERM "$(cat "$PIDFILE")"
for _ in $(seq 1 100); do
    sudo kill -0 "$(cat "$PIDFILE")" 2>/dev/null || break
    sleep 0.1
done
if netstat -rn -f inet | grep -q '203.0.113'; then
    echo 'route-not-removed'
    netstat -rn -f inet | head -20
    exit 1
fi
if netstat -rn -f inet6 | grep -q '2001:db8'; then
    echo 'ipv6-route-not-removed'
    netstat -rn -f inet6 | head -20
    exit 1
fi
if ifconfig "$DEVICE" >/dev/null 2>&1; then
    echo 'tun-device-still-present'
    exit 1
fi
[ -f "$STATE" ] && {
    echo 'state-file-not-removed'
    exit 1
}
echo 'macos-helper-down-ok'
echo 'macos-tun-helper-ok'
