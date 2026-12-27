#!/usr/bin/env bash
# Exercises the Windows helper: the sidecar creates a Wintun adapter, the helper
# configures it and routes a TEST-NET prefix, and `down --state` undoes it all.
# Runs in Git Bash on a Windows runner (administrator), so nothing here touches
# the default route.
set -euo pipefail

# Git Bash rewrites path-like arguments before they reach native programs. The
# device URL contains // and must arrive at the sidecar unchanged.
export MSYS2_ARG_CONV_EXCL='*'

winpath() {
    if command -v cygpath >/dev/null 2>&1; then
        cygpath -w "$1"
    else
        printf '%s' "$1"
    fi
}

HELPER="$(winpath "${HELPER:-$PWD/target/debug/bamdad-tun-helper.exe}")"
TUN2SOCKS="$(winpath "${BAMDAD_TUN2SOCKS:-$PWD/target/debug/bamdad-tun2socks.exe}")"
WORK=${TEMP:-/tmp}/bamdad-tun-win
STATE_POSIX="$WORK/state.txt"
STOP_POSIX="$WORK/stop"
CONTROL_POSIX="$WORK/control"
ACK_POSIX="$WORK/ack"
CONTROL="$(winpath "$CONTROL_POSIX")"
ACK="$(winpath "$ACK_POSIX")"
STATE="$(winpath "$STATE_POSIX")"
STOP="$(winpath "$STOP_POSIX")"
LOG="$WORK/helper.log"
IFACE=bamdad0
TEST_NET=203.0.113.0/24

[ -x "$HELPER" ] || {
    echo "helper not found: $HELPER" >&2
    exit 1
}
[ -x "$TUN2SOCKS" ] || {
    echo "tun2socks not found: $TUN2SOCKS" >&2
    exit 1
}
[ -f "$(dirname "$TUN2SOCKS")/wintun.dll" ] || {
    echo "wintun.dll not found next to $TUN2SOCKS" >&2
    exit 1
}

rm -rf "$WORK"
mkdir -p "$WORK"

cleanup() {
    [ -f "$STATE_POSIX" ] && "$HELPER" down --state "$STATE" >/dev/null 2>&1 || true
    netsh interface ipv4 delete route "$TEST_NET" "$IFACE" >/dev/null 2>&1 || true
}
trap cleanup EXIT

echo '--- starting the helper with tun2socks ---'
"$HELPER" up --name "$IFACE" --address 10.255.0.1/24 --mtu 1400 \
    --address6 fd00::1/64 --route "$TEST_NET" --route6 2001:db8::/32 \
    --dns 1.1.1.1 --state "$STATE" \
    --control-file "$CONTROL" --control-ack "$ACK" \
    --exec "$TUN2SOCKS" --device "tun://$IFACE" \
    --proxy socks5://127.0.0.1:11080 --loglevel warn \
    >"$LOG" 2>&1 &
HELPER_PID=$!
for _ in $(seq 1 1200); do
    grep -q '^ready' "$LOG" 2>/dev/null && break
    sleep 0.1
done
if ! grep -q '^ready' "$LOG"; then
    echo 'helper-did-not-start'
    cat "$LOG" || true
    echo '--- adapters ---'
    netsh interface show interface || true
    netsh interface ipv4 show interfaces || true
    powershell -NoProfile -Command "Get-NetAdapter -IncludeHidden | Format-Table -AutoSize" || true
    exit 1
fi

powershell -NoProfile -Command \
    "(Get-NetIPAddress -InterfaceAlias '$IFACE' -AddressFamily IPv4 -ErrorAction Stop).IPAddress -join ','" \
    | tr -d '\r' | grep -q '10.255.0.1' || {
    echo 'adapter-address-missing'
    powershell -NoProfile -Command "Get-NetIPAddress -InterfaceAlias '$IFACE' -ErrorAction SilentlyContinue" || true
    exit 1
}
powershell -NoProfile -Command \
    "(Get-NetIPAddress -InterfaceAlias '$IFACE' -AddressFamily IPv6 -ErrorAction Stop).IPAddress -join ','" \
    | tr -d '\r' | grep -q 'fd00::1' || {
    echo 'adapter-ipv6-address-missing'
    powershell -NoProfile -Command "Get-NetIPAddress -InterfaceAlias '$IFACE' -ErrorAction SilentlyContinue" || true
    exit 1
}
netsh interface ipv6 show route | grep -q '2001:db8' || {
    echo 'ipv6-route-missing'
    netsh interface ipv6 show route | head -30 || true
    exit 1
}
netsh interface ipv4 show route | grep -q '203.0.113.0/24' || {
    echo 'route-missing'
    netsh interface ipv4 show route | head -30 || true
    exit 1
}
grep -q 'route=203.0.113.0/24' "$STATE_POSIX" || {
    echo 'state-file-incomplete'
    cat "$STATE_POSIX" || true
    exit 1
}
grep -q 'route=2001:db8::/32' "$STATE_POSIX" || {
    echo 'state-file-has-no-ipv6-route'
    cat "$STATE_POSIX" || true
    exit 1
}
echo 'windows-helper-up-ok'
echo 'windows-helper-ipv6-ok'

echo '--- live split bypass update refreshes state ---'
printf 'bypass 203.0.113.9/32\n' >"$CONTROL_POSIX"
rm -f "$ACK_POSIX"
for _ in $(seq 1 80); do
    [ "$(cat "$ACK_POSIX" 2>/dev/null || true)" = "ok" ] && break
    sleep 0.1
done
if [ "$(cat "$ACK_POSIX" 2>/dev/null || true)" != "ok" ]; then
    echo 'windows-split-bypass-ack-missing'
    cat "$LOG" || true
    exit 1
fi
if grep -q '^route=203\.0\.113\.0/24$' "$STATE_POSIX"; then
    echo 'windows-split-state-stale-after-bypass'
    cat "$STATE_POSIX" || true
    exit 1
fi
if ! grep -q '^route=2001:db8::/32$' "$STATE_POSIX"; then
    echo 'windows-split-state-lost-ipv6-route'
    cat "$STATE_POSIX" || true
    exit 1
fi
if [ "$(grep -c '^route=' "$STATE_POSIX")" -lt 3 ]; then
    echo 'windows-split-state-missing-subtracted-routes'
    cat "$STATE_POSIX" || true
    exit 1
fi
echo 'windows-helper-split-bypass-ok'

echo '--- stopping via down --state ---'
"$HELPER" down --state "$STATE"

for _ in $(seq 1 100); do
    kill -0 "$HELPER_PID" 2>/dev/null || break
    sleep 0.1
done
if netsh interface ipv4 show route | grep -q '203.0.113'; then
    echo 'route-not-removed'
    netsh interface ipv4 show route | head -30 || true
    exit 1
fi
if powershell -NoProfile -Command \
    "if (Get-NetAdapter -IncludeHidden -Name '$IFACE' -ErrorAction SilentlyContinue) { exit 0 } else { exit 1 }"; then
    echo 'adapter-still-present'
    exit 1
fi
[ -f "$STATE_POSIX" ] && {
    echo 'state-file-not-removed'
    exit 1
}
echo 'windows-helper-down-ok'

echo '--- stopping through the stop file ---'
rm -f "$STOP_POSIX"
"$HELPER" up --name "$IFACE" --address 10.255.0.1/24 --mtu 1400 \
    --address6 fd00::1/64 --route "$TEST_NET" --route6 2001:db8::/32 \
    --dns 1.1.1.1 --state "$STATE" --stop-file "$STOP" \
    --exec "$TUN2SOCKS" --device "tun://$IFACE" \
    --proxy socks5://127.0.0.1:11080 --loglevel warn \
    >>"$LOG" 2>&1 &
HELPER_PID=$!
for _ in $(seq 1 1200); do
    [ -f "$STATE_POSIX" ] && break
    kill -0 "$HELPER_PID" 2>/dev/null || break
    sleep 0.1
done
[ -f "$STATE_POSIX" ] || {
    echo 'helper-did-not-start-for-stop-file-test'
    cat "$LOG" || true
    exit 1
}
echo stop >"$STOP_POSIX"
for _ in $(seq 1 300); do
    kill -0 "$HELPER_PID" 2>/dev/null || break
    sleep 0.1
done
if kill -0 "$HELPER_PID" 2>/dev/null; then
    echo 'helper-ignored-stop-file'
    exit 1
fi
wait "$HELPER_PID" || true
if netsh interface ipv4 show route | grep -q '203.0.113.0/24'; then
    echo 'route-not-removed-after-stop-file'
    exit 1
fi
[ -f "$STATE_POSIX" ] && {
    echo 'state-file-not-removed-after-stop-file'
    exit 1
}
[ -f "$STOP_POSIX" ] && {
    echo 'stop-file-not-removed'
    exit 1
}
echo 'windows-helper-stop-file-ok'
echo 'windows-tun-helper-ok'
