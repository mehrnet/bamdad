#!/usr/bin/env bash
# Desktop UI e2e: launch the real app for every proxy protocol/core and the
# native sidecars, auto-connect the seeded profile, fetch through the app's
# SOCKS listener, and assert the UI status/traffic state.
#
# Requires the test servers from e2e-proxy-servers.sh, wireguard-test-server.sh
# and openvpn-test-server.sh. Host-side client configs are passed in.
set -euo pipefail

APP_BIN="${APP_BIN:?set APP_BIN}"
STORE_BIN="${STORE_BIN:?set STORE_BIN}"
XRAY_BIN="${XRAY_BIN:?set XRAY_BIN}"
SINGBOX_BIN="${SINGBOX_BIN:?set SINGBOX_BIN}"
WG_BIN="${WG_BIN:-}"
OVPN_BIN="${OVPN_BIN:-}"
WG_CONF="${WG_CONF:-}"
OVPN_CONF="${OVPN_CONF:-}"
WORK="${BAMDAD_E2E_UI_DIR:-/tmp/bamdad-e2e-ui}"
SOCKS_PORT=10808
PROFILES=(xray-vless xray-vmess xray-trojan xray-shadowsocks \
    singbox-vless singbox-vmess singbox-trojan singbox-shadowsocks \
    wireguard openvpn)

rm -rf "$WORK"
mkdir -p "$WORK"

export BAMDAD_XRAY_BIN="$XRAY_BIN"
export BAMDAD_SINGBOX_BIN="$SINGBOX_BIN"
if [[ -n "$WG_BIN" ]]; then export BAMDAD_WG_BIN="$WG_BIN"; fi
if [[ -n "$OVPN_BIN" ]]; then export BAMDAD_OVPN_BIN="$OVPN_BIN"; fi

for id in "${PROFILES[@]}"; do
    data="$WORK/data-$id"
    mkdir -p "$data/bamdad"
    BAMDAD_E2E_SELECTED="$id" \
    BAMDAD_E2E_WG_CONF="$WG_CONF" \
    BAMDAD_E2E_OVPN_CONF="$OVPN_CONF" \
        "$STORE_BIN" "$data/bamdad/profiles.json"

    status="$WORK/status-$id.txt"
    rm -f "$status"
    XDG_DATA_HOME="$data" \
    BAMDAD_E2E_STATUS="$status" \
    BAMDAD_PREVIEW_CONNECT=1 \
        setsid "$APP_BIN" >"$WORK/app-$id.log" 2>&1 &
    app=$!

    connected=false
    for _ in $(seq 1 150); do
        if grep -q '^connected=true' "$status" 2>/dev/null; then
            connected=true
            break
        fi
        if ! kill -0 "$app" 2>/dev/null; then
            break
        fi
        sleep 0.4
    done
    if ! $connected; then
        echo "e2e-ui-$id-not-connected" >&2
        cat "$status" 2>/dev/null || true
        cat "$WORK/app-$id.log" >&2 || true
        kill -- -"$app" 2>/dev/null || kill "$app" 2>/dev/null || true
        wait "$app" 2>/dev/null || true
        exit 1
    fi

    code=""
    for _ in $(seq 1 20); do
        code=$(curl --socks5-hostname "127.0.0.1:$SOCKS_PORT" \
            --max-time 10 -sS -o /dev/null -w '%{http_code}' https://example.com || true)
        if [[ "$code" == "200" || "$code" == "301" || "$code" == "302" ]]; then
            break
        fi
        sleep 1
    done
    if [[ "$code" != "200" && "$code" != "301" && "$code" != "302" ]]; then
        echo "e2e-ui-$id-http-failed: $code" >&2
        cat "$status" 2>/dev/null || true
        cat "$WORK/app-$id.log" >&2 || true
        kill -- -"$app" 2>/dev/null || kill "$app" 2>/dev/null || true
        wait "$app" 2>/dev/null || true
        exit 1
    fi

    # The status hook is written from the Slint event loop. It proves the UI
    # state machine saw the connection and nonzero traffic counters. sing-box
    # telemetry samples on a one-second boundary, so allow a short delay.
    for _ in $(seq 1 20); do
        if grep -q '^down=' "$status" && ! grep -q '^down=0 B' "$status"; then
            break
        fi
        sleep 0.5
    done
    if ! grep -q '^connected=true' "$status" ||
        ! grep -q '^status=Connected' "$status" ||
        grep -q '^down=0 B' "$status"; then
        echo "e2e-ui-$id-state-not-updated" >&2
        cat "$status" >&2 || true
        kill -- -"$app" 2>/dev/null || kill "$app" 2>/dev/null || true
        wait "$app" 2>/dev/null || true
        exit 1
    fi
    echo "e2e-ui-$id-ok (http $code)"
    cat "$status" | sed 's/^/  /'

    win="$(xdotool search --name '^Bamdad$' 2>/dev/null | head -1 || true)"
    if [[ -n "$win" ]]; then
        import -window "$win" "$WORK/$id.png" 2>/dev/null || true
    fi

    kill -- -"$app" 2>/dev/null || kill "$app" 2>/dev/null || true
    wait "$app" 2>/dev/null || true
    # Let the core/sidecar release the fixed SOCKS port before the next launch.
    for _ in $(seq 1 30); do
        if ! python3 - <<'PYPORT' >/dev/null 2>&1
import socket
sock = socket.socket()
sock.settimeout(0.2)
try:
    sock.connect(("127.0.0.1", 10808))
    raise SystemExit(0)
except OSError:
    raise SystemExit(1)
finally:
    sock.close()
PYPORT
        then
            break
        fi
        sleep 0.2
    done
done

echo "e2e-ui-matrix-ok"
