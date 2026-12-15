#!/usr/bin/env bash
# Connected-probe e2e: connect through desktop tunnel mode to one config, then
# run Ping all while the tunnel remains up and assert another config gets a
# real HTTPS TTFB. The test servers are reached through a non-loopback host
# address, so the active tunnel must keep every profile endpoint bypassed.
set -euo pipefail

APP_BIN="${APP_BIN:?set APP_BIN}"
STORE_BIN="${STORE_BIN:?set STORE_BIN}"
XRAY_BIN="${XRAY_BIN:?set XRAY_BIN}"
SINGBOX_BIN="${SINGBOX_BIN:?set SINGBOX_BIN}"
TUN_HELPER="${TUN_HELPER:?set TUN_HELPER}"
TUN2SOCKS="${TUN2SOCKS:?set TUN2SOCKS}"
WORK="${BAMDAD_E2E_CONNECTED_DIR:-/tmp/bamdad-e2e-connected}"
HOST_IP="${BAMDAD_E2E_HOST:-$(hostname -I | awk '{print $1}')}"
DISPLAY_NUM="${DISPLAY:-:99}"

[ -n "$HOST_IP" ] || { echo 'could not determine host IP' >&2; exit 1; }

cleanup() {
    if [ -n "${APP_PID:-}" ]; then
        kill "$APP_PID" 2>/dev/null || true
        wait "$APP_PID" 2>/dev/null || true
    fi
}
trap cleanup EXIT

rm -rf "$WORK"
mkdir -p "$WORK"
data="$WORK/data"
mkdir -p "$data/bamdad" "$WORK/home"
store="$data/bamdad/profiles.json"
status="$WORK/status.txt"

# Keep the helper on a TEST-NET split route instead of replacing the runner's
# default route: the local test servers share this host, and if their internet
# egress entered the tunnel they would loop back into the test proxy.
BAMDAD_E2E_SELECTED=xray-vless \
BAMDAD_E2E_HOST="$HOST_IP" \
BAMDAD_E2E_TUNNEL=1 \
BAMDAD_E2E_TUNNEL_ROUTES="203.0.113.0/24" \
    "$STORE_BIN" "$store"

# The helper needs root only for the TUN device and routes. Give it a setuid
# bit and run the app as the invoking user, exactly like a normal desktop.
sudo chown root "$TUN_HELPER"
sudo chmod 4755 "$TUN_HELPER"

DISPLAY="$DISPLAY_NUM" \
HOME="$WORK/home" \
XDG_DATA_HOME="$data" \
BAMDAD_XRAY_BIN="$XRAY_BIN" \
BAMDAD_SINGBOX_BIN="$SINGBOX_BIN" \
BAMDAD_TUN_HELPER="$TUN_HELPER" \
BAMDAD_TUN2SOCKS="$TUN2SOCKS" \
BAMDAD_TUN_NO_POLKIT=1 \
BAMDAD_E2E_STATUS="$status" \
BAMDAD_PREVIEW_CONNECT=1 \
BAMDAD_E2E_PING_AFTER_CONNECT=1 \
    "$APP_BIN" >"$WORK/app.log" 2>&1 &
APP_PID=$!

connected=false
for _ in $(seq 1 200); do
    if grep -q '^connected=true' "$status" 2>/dev/null &&
        grep -q 'desktop tunnel up' "$status" 2>/dev/null; then
        connected=true
        break
    fi
    if ! kill -0 "$APP_PID" 2>/dev/null; then
        break
    fi
    sleep 0.4
done
if ! $connected; then
    echo 'connected-probe: tunnel did not come up' >&2
    cat "$status" 2>/dev/null || true
    cat "$WORK/app.log" || true
    cat "$data/bamdad/run/tun.log" 2>/dev/null || true
    exit 1
fi
echo 'connected-probe: tunnel up'

probed=false
for _ in $(seq 1 180); do
    if grep -Eq '^ping=xray-vmess=[0-9]+ ms:[23]$' "$status" 2>/dev/null; then
        probed=true
        break
    fi
    sleep 0.5
done
if ! $probed; then
    echo 'connected-probe: second config did not produce a live ping' >&2
    grep '^ping=' "$status" 2>/dev/null || true
    tail -120 "$status" 2>/dev/null || true
    cat "$WORK/app.log" || true
    cat "$data/bamdad/run/tun.log" 2>/dev/null || true
    exit 1
fi

if ! grep -q '^connected=true' "$status"; then
    echo 'connected-probe: connection dropped while probing' >&2
    cat "$status" || true
    exit 1
fi
if ! grep -Eq '^ping=xray-vless=[0-9]+ ms:[23]$' "$status" 2>/dev/null; then
    echo 'connected-probe: active config did not produce a live ping' >&2
    grep '^ping=' "$status" || true
    exit 1
fi
echo 'connected-probe: active and second config pinged while connected'
grep '^ping=' "$status"
echo 'connected-probe-ok'
