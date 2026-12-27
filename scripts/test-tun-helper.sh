#!/usr/bin/env bash
# Exercises the privileged desktop TUN helper inside a throwaway network
# namespace: it must create the device, route the default through it, keep the
# endpoint reachable over the physical link, and restore everything on SIGTERM.
set -euo pipefail

NS=bamdad-tun-test
HELPER=${HELPER:-$PWD/target/debug/bamdad-tun-helper}
LOG=/tmp/bamdad-tun-helper.log
STATE=/run/bamdad-tun-test.state
STOPFILE=/tmp/bamdad-tun-helper.stop
RESOLV=/tmp/bamdad-tun-resolv.conf
PIDFILE=/tmp/bamdad-tun-helper.pid
CONTROL=/tmp/bamdad-tun-helper.control
ACK=/tmp/bamdad-tun-helper.ack
RESTART=/tmp/bamdad-tun-helper.restart
PAYLOAD_FAILURE=/tmp/bamdad-tun-helper.payload-failure

[ -x "$HELPER" ] || {
    echo "helper not found: $HELPER (cargo build -p bamdad-tun-helper)" >&2
    exit 1
}

cleanup() {
    sudo ip netns del "$NS" 2>/dev/null || true
    sudo rm -f "$STATE" "$STOPFILE" "$PIDFILE" "$RESOLV" "${RESOLV}.bamdad-backup" "$CONTROL" "$ACK" "$RESTART" "$PAYLOAD_FAILURE"
}

check_split_state() {
    local must_cover=$1
    local must_not_cover=$2
    sudo python3 - "$STATE" "$must_cover" "$must_not_cover" <<'PY'
import ipaddress
import sys

state_path, must_cover, must_not_cover = sys.argv[1:4]
routes = []
with open(state_path) as handle:
    for line in handle:
        line = line.strip()
        if line.startswith("route="):
            routes.append(ipaddress.ip_network(line[len("route="):], strict=False))
if not routes:
    raise SystemExit("state has no split routes")
for value in must_not_cover.split(","):
    if not value:
        continue
    address = ipaddress.ip_address(value)
    if any(address in route for route in routes):
        raise SystemExit(f"stale split state still covers bypass {address}: {routes}")
for value in must_cover.split(","):
    if not value:
        continue
    address = ipaddress.ip_address(value)
    if not any(address in route for route in routes):
        raise SystemExit(f"split state lost coverage for {address}: {routes}")
PY
}
trap cleanup EXIT

sudo ip netns del "$NS" 2>/dev/null || true
sudo ip netns add "$NS"
sudo ip -n "$NS" link set lo up
sudo ip -n "$NS" link add dummy0 type dummy
sudo ip -n "$NS" addr add 192.0.2.1/24 dev dummy0
sudo ip -n "$NS" link set dummy0 up
sudo ip -n "$NS" route add default via 192.0.2.1 dev dummy0

echo '--- starting the helper ---'
sudo rm -f "$LOG" "$STOPFILE" "$CONTROL" "$ACK" "$RESTART" "$PAYLOAD_FAILURE"
printf 'nameserver 192.0.2.53\nsearch example.test\n' | sudo tee "$RESOLV" >/dev/null
sudo bash -c "ip netns exec '$NS' '$HELPER' up --name bamdad0 --address 10.255.0.1/24 \
    --mtu 1400 --bypass 203.0.113.7/32 --bypass 192.0.2.0/24 \
    --dns 203.0.113.53 --dns-method file --resolv-conf '$RESOLV' \
    --uid $(id -u) --gid $(id -g) \
    --state '$STATE' --stop-file '$STOPFILE' \
    --control-file '$CONTROL' --control-ack '$ACK' --restart-file '$RESTART' \
    --payload-failure-file '$PAYLOAD_FAILURE' \
    --exec /bin/sleep 300 \
    >'$LOG' 2>&1 & echo \$! > '$PIDFILE'"
PID=$(cat "$PIDFILE")
for _ in $(seq 1 50); do
    grep -q '^ready' "$LOG" 2>/dev/null && break
    sleep 0.1
done
if ! grep -q '^ready' "$LOG"; then
    echo 'helper-did-not-start'
    cat "$LOG" || true
    exit 1
fi

ROUTES=$(sudo ip -n "$NS" route)
echo "$ROUTES"
grep -q '^default dev bamdad0' <<<"$ROUTES" || {
    echo 'default-route-not-on-tun'
    exit 1
}
grep -q '203.0.113.7 via 192.0.2.1 dev dummy0' <<<"$ROUTES" || {
    echo 'bypass-route-missing'
    exit 1
}
sudo ip -n "$NS" route show 192.0.2.0/24 | grep -q 'proto kernel' || {
    echo 'existing-connected-route-replaced-by-bypass'
    sudo ip -n "$NS" route show 192.0.2.0/24 || true
    exit 1
}
grep -q '^bypass=192.0.2.0/24$' "$STATE" && {
    echo 'existing-connected-route-recorded-as-added'
    sudo cat "$STATE" || true
    exit 1
}
sudo ip -n "$NS" link show bamdad0 | grep -q 'mtu 1400' || {
    echo 'tun-mtu-wrong'
    exit 1
}
grep -q '203.0.113.7' "$STATE" || {
    echo 'state-file-incomplete'
    exit 1
}
grep -q '^nameserver 203.0.113.53$' "$RESOLV" || {
    echo 'dns-not-applied'
    cat "$RESOLV" || true
    exit 1
}
grep -q '^nameserver 192.0.2.53$' "${RESOLV}.bamdad-backup" || {
    echo 'dns-backup-missing'
    cat "${RESOLV}.bamdad-backup" || true
    exit 1
}
echo 'helper-up-ok'
echo 'helper-dns-ok'

echo '--- payload crash keeps the tunnel and reports through the failure file ---'
CHILD=$(sudo pgrep -P "$PID" sleep | head -1)
[ -n "$CHILD" ] || {
    echo 'payload-child-missing'
    exit 1
}
sudo kill -9 "$CHILD"
for _ in $(seq 1 100); do
    grep -q 'payload exited while holding tunnel' "$LOG" 2>/dev/null && break
    sleep 0.1
done
grep -q 'payload exited while holding tunnel' "$LOG" || {
    echo 'payload-exit-not-detected'
    cat "$LOG" || true
    exit 1
}
for _ in $(seq 1 100); do
    NEW_CHILD=$(sudo pgrep -P "$PID" sleep | head -1)
    [ -n "$NEW_CHILD" ] && [ "$NEW_CHILD" != "$CHILD" ] && break
    sleep 0.1
done
[ -n "${NEW_CHILD:-}" ] && [ "$NEW_CHILD" != "$CHILD" ] || {
    echo 'payload-not-respawned'
    ps -ef || true
    exit 1
}
grep -q 'payload exited' "$PAYLOAD_FAILURE" || {
    echo 'payload-failure-marker-missing'
    cat "$PAYLOAD_FAILURE" 2>/dev/null || true
    exit 1
}
sudo kill -0 "$PID" || {
    echo 'helper-exited-with-payload'
    cat "$LOG" || true
    exit 1
}
grep -q '^default dev bamdad0' <<<"$(sudo ip -n "$NS" route)" || {
    echo 'default-route-lost-with-payload-exit'
    sudo ip -n "$NS" route || true
    exit 1
}
echo 'helper-payload-respawn-ok'

echo '--- live bypass update through the control file ---'
printf 'bypass 198.51.100.9/32\nbypass 192.0.2.0/24\n' | sudo tee "$CONTROL" >/dev/null
sudo rm -f "$ACK"
for _ in $(seq 1 80); do
    [ "$(sudo cat "$ACK" 2>/dev/null || true)" = "ok" ] && break
    sleep 0.1
done
if [ "$(sudo cat "$ACK" 2>/dev/null || true)" != "ok" ]; then
    echo 'control-ack-missing'
    cat "$LOG" || true
    exit 1
fi
ROUTES=$(sudo ip -n "$NS" route)
grep -q '198.51.100.9 via 192.0.2.1 dev dummy0' <<<"$ROUTES" || {
    echo 'live-bypass-route-missing'
    echo "$ROUTES"
    exit 1
}
grep -q 'bypass=198.51.100.9/32' "$STATE" || {
    echo 'live-bypass-not-in-state'
    sudo cat "$STATE" || true
    exit 1
}
sudo ip -n "$NS" route show 192.0.2.0/24 | grep -q 'proto kernel' || {
    echo 'live-bypass-replaced-existing-connected-route'
    sudo ip -n "$NS" route show 192.0.2.0/24 || true
    exit 1
}
grep -q '^bypass=192.0.2.0/24$' "$STATE" && {
    echo 'live-bypass-recorded-existing-connected-route'
    sudo cat "$STATE" || true
    exit 1
}
echo 'helper-live-bypass-ok'

echo '--- native OpenVPN dual-stack address control ---'
printf 'replace-addr 10.8.0.2/24 10.8.0.1\nreplace-addr fd00::2/64 fd00::1\nbypass 198.51.100.9/32\nroute 198.51.100.9/32\ndns 203.0.113.54\n' \
    | sudo tee "$CONTROL" >/dev/null
sudo rm -f "$ACK"
for _ in $(seq 1 80); do
    [ "$(sudo cat "$ACK" 2>/dev/null || true)" = "ok" ] && break
    sleep 0.1
done
if [ "$(sudo cat "$ACK" 2>/dev/null || true)" != "ok" ]; then
    echo 'dual-stack-control-ack-missing'
    cat "$LOG" || true
    exit 1
fi
sudo ip -n "$NS" -4 addr show dev bamdad0 | grep -q '10.8.0.2/24' || {
    echo 'dual-stack-ipv4-address-missing'
    sudo ip -n "$NS" addr show dev bamdad0 || true
    exit 1
}
sudo ip -n "$NS" -6 addr show dev bamdad0 | grep -q 'fd00::2/64' || {
    echo 'dual-stack-ipv6-address-missing'
    sudo ip -n "$NS" addr show dev bamdad0 || true
    exit 1
}
grep -q '^nameserver 203.0.113.54$' "$RESOLV" || {
    echo 'pushed-dns-not-applied'
    cat "$RESOLV" || true
    exit 1
}
sudo ip -n "$NS" route get 198.51.100.9 | grep -q 'dev dummy0' || {
    echo 'server-route-overrode-physical-bypass'
    sudo ip -n "$NS" route get 198.51.100.9 || true
    exit 1
}
echo 'helper-dual-stack-address-ok'
echo 'helper-pushed-dns-ok'

echo '--- hot payload restart preserves tunnel state ---'
printf '/bin/sh\n-c\necho first-payload-restarted; exec sleep 300\n' \
    | sudo tee "$RESTART" >/dev/null
for _ in $(seq 1 100); do
    grep -q 'first-payload-restarted' "$LOG" 2>/dev/null && break
    sleep 0.1
done
if ! grep -q 'first-payload-restarted' "$LOG"; then
    echo 'hot-restart-payload-missing'
    cat "$LOG" || true
    exit 1
fi
sudo kill -0 "$PID" 2>/dev/null || {
    echo 'hot-restart-helper-exited'
    cat "$LOG" || true
    exit 1
}
test -f "$STATE" || {
    echo 'hot-restart-state-missing'
    exit 1
}
ROUTES=$(sudo ip -n "$NS" route)
grep -q '^default dev bamdad0' <<<"$ROUTES" || {
    echo 'hot-restart-default-route-lost'
    echo "$ROUTES"
    exit 1
}
grep -q '203.0.113.7 via 192.0.2.1 dev dummy0' <<<"$ROUTES" || {
    echo 'hot-restart-bypass-route-lost'
    echo "$ROUTES"
    exit 1
}
grep -q '198.51.100.9 via 192.0.2.1 dev dummy0' <<<"$ROUTES" || {
    echo 'hot-restart-live-bypass-lost'
    echo "$ROUTES"
    exit 1
}
grep -q '^nameserver 203.0.113.54$' "$RESOLV" || {
    echo 'hot-restart-dns-lost'
    cat "$RESOLV" || true
    exit 1
}
sudo ip -n "$NS" -4 addr show dev bamdad0 | grep -q '10.8.0.2/24' || {
    echo 'hot-restart-ipv4-address-lost'
    exit 1
}
sudo ip -n "$NS" -6 addr show dev bamdad0 | grep -q 'fd00::2/64' || {
    echo 'hot-restart-ipv6-address-lost'
    exit 1
}
sudo ip -n "$NS" link show bamdad0 | grep -q 'mtu 1400' || {
    echo 'hot-restart-mtu-lost'
    exit 1
}
echo 'helper-hot-restart-ok'

echo '--- stopping the helper through the stop file ---'
echo stop | sudo tee "$STOPFILE" >/dev/null
for _ in $(seq 1 50); do
    sudo kill -0 "$PID" 2>/dev/null || break
    sleep 0.1
done
if sudo kill -0 "$PID" 2>/dev/null; then
    echo 'helper-did-not-exit'
    exit 1
fi

ROUTES=$(sudo ip -n "$NS" route)
echo "$ROUTES"
grep -q 'default via 192.0.2.1 dev dummy0' <<<"$ROUTES" || {
    echo 'default-route-not-restored'
    exit 1
}
if grep -q '203.0.113.7' <<<"$ROUTES"; then
    echo 'bypass-route-not-removed'
    exit 1
fi
if grep -q '198.51.100.9' <<<"$ROUTES"; then
    echo 'live-bypass-route-not-removed'
    exit 1
fi
sudo ip -n "$NS" route show 192.0.2.0/24 | grep -q 'proto kernel' || {
    echo 'existing-connected-route-lost-after-stop'
    sudo ip -n "$NS" route show 192.0.2.0/24 || true
    exit 1
}
if sudo ip -n "$NS" link show bamdad0 >/dev/null 2>&1; then
    echo 'tun-device-still-present'
    exit 1
fi
[ -f "$STATE" ] && {
    echo 'state-file-not-removed'
    exit 1
}
grep -q '^nameserver 192.0.2.53$' "$RESOLV" || {
    echo 'dns-not-restored'
    cat "$RESOLV" || true
    exit 1
}
grep -q '^search example.test$' "$RESOLV" || {
    echo 'dns-search-not-restored'
    cat "$RESOLV" || true
    exit 1
}
[ -f "${RESOLV}.bamdad-backup" ] && {
    echo 'dns-backup-not-removed'
    exit 1
}
[ -f "$STOPFILE" ] && {
    echo 'stop-file-not-removed'
    exit 1
}
echo 'helper-down-ok'
echo 'tun-helper-ok'

echo '--- split tunnel subtracts bypass routes ---'
sudo rm -f "$LOG" "$STOPFILE" "$CONTROL" "$ACK" "$STATE" "$RESOLV" "${RESOLV}.bamdad-backup" "$RESTART"
printf 'nameserver 192.0.2.53\n' | sudo tee "$RESOLV" >/dev/null
sudo bash -c "ip netns exec '$NS' '$HELPER' up --name bamdad0 --address 10.255.0.1/24 \
    --mtu 1400 --route 198.51.100.0/24 --bypass 198.51.100.9/32 \
    --uid $(id -u) --gid $(id -g) \
    --state '$STATE' --stop-file '$STOPFILE' \
    --control-file '$CONTROL' --control-ack '$ACK' --restart-file '$RESTART' \
    --exec /bin/sleep 300 \
    >'$LOG' 2>&1 & echo \$! > '$PIDFILE'"
PID=$(cat "$PIDFILE")
for _ in $(seq 1 50); do
    grep -q '^ready' "$LOG" 2>/dev/null && break
    sleep 0.1
done
if ! grep -q '^ready' "$LOG"; then
    echo 'split-helper-did-not-start'
    cat "$LOG" || true
    exit 1
fi
SPLIT_ROUTES=$(sudo ip -n "$NS" route)
echo "$SPLIT_ROUTES"
if grep -q '^198.51.100.0/24 dev bamdad0' <<<"$SPLIT_ROUTES"; then
    echo 'split-route-not-subtracted-by-bypass'
    exit 1
fi
sudo ip -n "$NS" route get 198.51.100.9 | grep -q 'dev dummy0' || {
    echo 'split-bypass-captured-by-tunnel'
    sudo ip -n "$NS" route get 198.51.100.9 || true
    exit 1
}
sudo ip -n "$NS" route get 198.51.100.20 | grep -q 'dev bamdad0' || {
    echo 'split-non-bypass-not-routed-to-tunnel'
    sudo ip -n "$NS" route get 198.51.100.20 || true
    exit 1
}
check_split_state 198.51.100.20 198.51.100.9 || {
    echo 'split-state-route-mismatch'
    sudo cat "$STATE" || true
    exit 1
}
echo 'helper-split-bypass-ok'

echo '--- live bypass update subtracts from a split route ---'
printf 'bypass 198.51.100.10/32\nroute 0.0.0.0/0\nroute 203.0.113.77/32\ndns 203.0.113.54\n' \
    | sudo tee "$CONTROL" >/dev/null
sudo rm -f "$ACK"
for _ in $(seq 1 80); do
    [ "$(sudo cat "$ACK" 2>/dev/null || true)" = "ok" ] && break
    sleep 0.1
done
if [ "$(sudo cat "$ACK" 2>/dev/null || true)" != "ok" ]; then
    echo 'split-control-ack-missing'
    cat "$LOG" || true
    exit 1
fi
if sudo ip -n "$NS" route get 198.51.100.10 | grep -q 'dev bamdad0'; then
    echo 'live-split-bypass-captured-by-tunnel'
    sudo ip -n "$NS" route get 198.51.100.10 || true
    exit 1
fi
sudo ip -n "$NS" route get 198.51.100.20 | grep -q 'dev bamdad0' || {
    echo 'live-split-route-lost-other-prefix'
    sudo ip -n "$NS" route get 198.51.100.20 || true
    exit 1
}
sudo ip -n "$NS" route | grep -q '^default via 192.0.2.1 dev dummy0' || {
    echo 'control-route-overrode-split-default'
    sudo ip -n "$NS" route || true
    exit 1
}
sudo ip -n "$NS" route get 203.0.113.77 | grep -q 'dev dummy0' || {
    echo 'control-route-widened-split-tunnel'
    sudo ip -n "$NS" route get 203.0.113.77 || true
    exit 1
}
grep -q '^nameserver 192.0.2.53$' "$RESOLV" || {
    echo 'control-dns-changed-split-resolver'
    cat "$RESOLV" || true
    exit 1
}
check_split_state 198.51.100.20 198.51.100.9,198.51.100.10 || {
    echo 'live-split-state-stale-after-bypass'
    sudo cat "$STATE" || true
    exit 1
}
echo 'helper-split-live-bypass-ok'

echo '--- hot restart preserves dynamic split bypasses ---'
printf '/bin/sh\n-c\necho split-payload-restarted; exec sleep 300\n' \
    | sudo tee "$RESTART" >/dev/null
for _ in $(seq 1 100); do
    grep -q 'split-payload-restarted' "$LOG" 2>/dev/null && break
    sleep 0.1
done
if ! grep -q 'split-payload-restarted' "$LOG"; then
    echo 'split-hot-restart-payload-missing'
    cat "$LOG" || true
    exit 1
fi
sudo kill -0 "$PID" 2>/dev/null || {
    echo 'split-hot-restart-helper-exited'
    exit 1
}
test -f "$STATE" || {
    echo 'split-hot-restart-state-missing'
    exit 1
}
if sudo ip -n "$NS" route get 198.51.100.10 | grep -q 'dev bamdad0'; then
    echo 'split-hot-restart-bypass-lost'
    sudo ip -n "$NS" route get 198.51.100.10 || true
    exit 1
fi
sudo ip -n "$NS" route get 198.51.100.20 | grep -q 'dev bamdad0' || {
    echo 'split-hot-restart-route-lost'
    sudo ip -n "$NS" route get 198.51.100.20 || true
    exit 1
}
# The replacement OpenVPN sidecar rewrites its control file without the
# bypass line added earlier; the helper must still subtract it from routes.
printf 'mtu 1400\n' | sudo tee "$CONTROL" >/dev/null
sudo rm -f "$ACK"
for _ in $(seq 1 80); do
    [ "$(sudo cat "$ACK" 2>/dev/null || true)" = "ok" ] && break
    sleep 0.1
done
if [ "$(sudo cat "$ACK" 2>/dev/null || true)" != "ok" ]; then
    echo 'split-hot-restart-control-ack-missing'
    cat "$LOG" || true
    exit 1
fi
if sudo ip -n "$NS" route get 198.51.100.10 | grep -q 'dev bamdad0'; then
    echo 'split-rewrite-lost-dynamic-bypass'
    sudo ip -n "$NS" route get 198.51.100.10 || true
    exit 1
fi
sudo ip -n "$NS" route get 198.51.100.20 | grep -q 'dev bamdad0' || {
    echo 'split-rewrite-lost-route'
    sudo ip -n "$NS" route get 198.51.100.20 || true
    exit 1
}
check_split_state 198.51.100.20 198.51.100.9,198.51.100.10 || {
    echo 'split-rewrite-lost-state-bypass'
    sudo cat "$STATE" || true
    exit 1
}
echo 'helper-split-hot-restart-ok'

echo '--- stopping split helper restores routing ---'
echo stop | sudo tee "$STOPFILE" >/dev/null
for _ in $(seq 1 50); do
    sudo kill -0 "$PID" 2>/dev/null || break
    sleep 0.1
done
if sudo kill -0 "$PID" 2>/dev/null; then
    echo 'split-helper-did-not-exit'
    exit 1
fi
SPLIT_ROUTES=$(sudo ip -n "$NS" route)
echo "$SPLIT_ROUTES"
grep -q 'default via 192.0.2.1 dev dummy0' <<<"$SPLIT_ROUTES" || {
    echo 'split-default-route-not-restored'
    exit 1
}
if grep -q 'dev bamdad0' <<<"$SPLIT_ROUTES"; then
    echo 'split-route-not-removed'
    exit 1
fi
[ -f "$STATE" ] && {
    echo 'split-state-file-not-removed'
    exit 1
}
echo 'helper-split-down-ok'

echo '--- crash recovery through down --state ---'
sudo rm -f "$LOG" "$STOPFILE" "$CONTROL" "$ACK" "$STATE" "$RESOLV" "${RESOLV}.bamdad-backup" "$RESTART"
printf 'nameserver 192.0.2.53\n' | sudo tee "$RESOLV" >/dev/null
sudo bash -c "ip netns exec '$NS' '$HELPER' up --name bamdad0 --address 10.255.0.1/24 \
    --mtu 1400 --bypass 203.0.113.7/32 \
    --dns 203.0.113.53 --dns-method file --resolv-conf '$RESOLV' \
    --state '$STATE' --stop-file '$STOPFILE' \
    --control-file '$CONTROL' --control-ack '$ACK' --restart-file '$RESTART' \
    --exec /bin/sleep 300 \
    >'$LOG' 2>&1 & echo \$! > '$PIDFILE'"
PID=$(cat "$PIDFILE")
for _ in $(seq 1 50); do
    grep -q '^ready' "$LOG" 2>/dev/null && break
    sleep 0.1
done
if ! grep -q '^ready' "$LOG"; then
    echo 'crash-recovery-helper-did-not-start'
    cat "$LOG" || true
    exit 1
fi
test -f "$STATE"
sudo kill -9 "$PID" 2>/dev/null || true
sleep 1
sudo bash -c "ip netns exec '$NS' '$HELPER' down --state '$STATE'"
[ -f "$STATE" ] && {
    echo 'crash-recovery-state-not-removed'
    exit 1
}
CRASH_ROUTES=$(sudo ip -n "$NS" route)
grep -q 'default via 192.0.2.1 dev dummy0' <<<"$CRASH_ROUTES" || {
    echo 'crash-recovery-default-route-missing'
    echo "$CRASH_ROUTES"
    exit 1
}
if grep -q '203.0.113.7' <<<"$CRASH_ROUTES"; then
    echo 'crash-recovery-bypass-route-left-behind'
    echo "$CRASH_ROUTES"
    exit 1
fi
grep -q '^nameserver 192.0.2.53$' "$RESOLV" || {
    echo 'crash-recovery-dns-not-restored'
    cat "$RESOLV" || true
    exit 1
}
echo 'helper-crash-recovery-ok'
