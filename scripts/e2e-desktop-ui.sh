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
PROBE_BIN="${PROBE_BIN:-}"
WG_CONF="${WG_CONF:-}"
OVPN_CONF="${OVPN_CONF:-}"
WORK="${BAMDAD_E2E_UI_DIR:-/tmp/bamdad-e2e-ui}"
SOCKS_PORT=10808
if [[ -n "${BAMDAD_E2E_PROFILES:-}" ]]; then
    read -r -a PROFILES <<< "$BAMDAD_E2E_PROFILES"
else
    PROFILES=(xray-vless xray-vmess xray-trojan xray-shadowsocks \
        singbox-vless singbox-vmess singbox-trojan singbox-shadowsocks \
        wireguard openvpn)
fi
DARWIN=false
if [[ "$(uname -s)" == "Darwin" ]]; then
    DARWIN=true
fi

# Stop one app instance and its core without touching the shared test
# servers, which are launched from the same xray/sing-box binary.
stop_macos_app() {
    local app="$1" status="$2"
    kill "$app" 2>/dev/null || true
    local core_pid
    core_pid="$(sed -E -n 's/.*(Xray|sing-box) running \(pid ([0-9]+)\).*/\2/p' "$status" 2>/dev/null | tail -1)"
    if [[ -n "$core_pid" ]]; then
        kill "$core_pid" 2>/dev/null || true
    fi
    for child in $(pgrep -P "$app" 2>/dev/null || true); do
        kill "$child" 2>/dev/null || true
    done
    wait "$app" 2>/dev/null || true
    # A core that survived the app can still hold the fixed listener ports.
    # Kill only the listeners on Bamdad's own ports, never the test servers.
    for port in 10808 10809; do
        for pid in $(lsof -t -nP -iTCP:"$port" -sTCP:LISTEN 2>/dev/null || true); do
            kill "$pid" 2>/dev/null || true
        done
    done
}

rm -rf "$WORK"
mkdir -p "$WORK"

export BAMDAD_XRAY_BIN="$XRAY_BIN"
export BAMDAD_SINGBOX_BIN="$SINGBOX_BIN"
if [[ -n "$WG_BIN" ]]; then export BAMDAD_WG_BIN="$WG_BIN"; fi
if [[ -n "$OVPN_BIN" ]]; then export BAMDAD_OVPN_BIN="$OVPN_BIN"; fi

for id in "${PROFILES[@]}"; do
    data="$WORK/data-$id"
    if $DARWIN; then
        store="$data/home/Library/Application Support/bamdad/profiles.json"
        mkdir -p "$(dirname "$store")"
    else
        store="$data/bamdad/profiles.json"
        mkdir -p "$(dirname "$store")"
    fi
    BAMDAD_E2E_SELECTED="$id" \
    BAMDAD_E2E_WG_CONF="$WG_CONF" \
    BAMDAD_E2E_OVPN_CONF="$OVPN_CONF" \
        "$STORE_BIN" "$store"

    status="$WORK/status-$id.txt"
    rm -f "$status"
    if $DARWIN; then
        HOME="$data/home" \
        BAMDAD_E2E_STATUS="$status" \
        BAMDAD_E2E_DUMP_CONFIG="$WORK/configs" \
        BAMDAD_PREVIEW_CONNECT=1 \
            "$APP_BIN" >"$WORK/app-$id.log" 2>&1 &
        app=$!
    else
        XDG_DATA_HOME="$data" \
        BAMDAD_E2E_STATUS="$status" \
        BAMDAD_E2E_DUMP_CONFIG="$WORK/configs" \
        BAMDAD_PREVIEW_CONNECT=1 \
            setsid "$APP_BIN" >"$WORK/app-$id.log" 2>&1 &
        app=$!
    fi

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
        tail -80 /tmp/bamdad-e2e/xray.log >&2 || true
        tail -80 /tmp/bamdad-e2e/singbox.log >&2 || true
        if $DARWIN; then
            stop_macos_app "$app" "$status"
        else
            kill -- -"$app" 2>/dev/null || kill "$app" 2>/dev/null || true
            wait "$app" 2>/dev/null || true
        fi
        exit 1
    fi

    # The app's own exit-IP lookup uses plain HTTP to these hosts and is a
    # reliable data-plane check across cores. The rustls gstatic probe is
    # covered by the separate protocol matrix.
    code=""
    # IPv4 literals keep the UI check independent of the platform's IPv6
    # preference; the protocol matrix covers domain/TLS resolution.
    for endpoint in https://1.1.1.1/cdn-cgi/trace https://1.0.0.1/cdn-cgi/trace; do
        for _ in $(seq 1 10); do
            code=$(curl --socks5 "127.0.0.1:$SOCKS_PORT" \
                --max-time 10 -sS -o /dev/null -w '%{http_code}' "$endpoint" || true)
            if [[ "$code" == "200" || "$code" == "204" || "$code" == "301" || "$code" == "302" ]]; then
                break
            fi
            sleep 1
        done
        if [[ "$code" == "200" || "$code" == "204" || "$code" == "301" || "$code" == "302" ]]; then
            break
        fi
    done
    if [[ "$code" != "200" && "$code" != "204" && "$code" != "301" && "$code" != "302" ]]; then
        echo "e2e-ui-$id-http-failed: $code" >&2
        cat "$status" 2>/dev/null || true
        cat "$WORK/app-$id.log" >&2 || true
        xray_pid="$(sed -n 's/.*Xray running (pid \([0-9][0-9]*\)).*/\1/p' "$status" 2>/dev/null | tail -1)"
        if [[ -n "$xray_pid" ]]; then
            echo "--- xray process $xray_pid ---" >&2
            ps -o pid,ppid,stat,command -p "$xray_pid" >&2 || true
            lsof -nP -p "$xray_pid" -a -i 2>/dev/null | head -60 >&2 || true
        fi
        tail -120 /tmp/bamdad-e2e/xray.log >&2 || true
        tail -120 /tmp/bamdad-e2e/singbox.log >&2 || true
        if $DARWIN; then
            stop_macos_app "$app" "$status"
        else
            kill -- -"$app" 2>/dev/null || kill "$app" 2>/dev/null || true
            wait "$app" 2>/dev/null || true
        fi
        exit 1
    fi
    probe="http $code"

    # The status hook is written from the Slint event loop. It proves the UI
    # state machine saw the connection and nonzero traffic counters. sing-box
    # telemetry samples on a one-second boundary, so allow a short delay.
    for _ in $(seq 1 20); do
        if grep -q '^down=' "$status" && ! grep -q '^down=0 B' "$status"; then
            break
        fi
        # sing-box's Clash /traffic endpoint reports per-second rates; a single
        # short probe can fall between samples. Keep a little traffic flowing
        # while the UI telemetry catches up.
        curl --socks5 "127.0.0.1:$SOCKS_PORT" \
            --max-time 5 -sS -o /dev/null https://1.1.1.1/cdn-cgi/trace || true
        sleep 0.5
    done
    if ! grep -q '^connected=true' "$status" ||
        ! grep -q '^status=Connected' "$status" ||
        grep -q '^down=0 B' "$status"; then
        echo "e2e-ui-$id-state-not-updated" >&2
        cat "$status" >&2 || true
        tail -80 /tmp/bamdad-e2e/xray.log >&2 || true
        tail -80 /tmp/bamdad-e2e/singbox.log >&2 || true
        if $DARWIN; then
            stop_macos_app "$app" "$status"
        else
            kill -- -"$app" 2>/dev/null || kill "$app" 2>/dev/null || true
            wait "$app" 2>/dev/null || true
        fi
        exit 1
    fi
    echo "e2e-ui-$id-ok ($probe)"
    cat "$status" | sed 's/^/  /'

    if command -v xdotool >/dev/null 2>&1 && command -v import >/dev/null 2>&1; then
        win="$(xdotool search --name '^Bamdad$' 2>/dev/null | head -1 || true)"
        if [[ -n "$win" ]]; then
            import -window "$win" "$WORK/$id.png" 2>/dev/null || true
        fi
    elif command -v screencapture >/dev/null 2>&1; then
        screencapture -x "$WORK/$id.png" 2>/dev/null || true
    fi

    if $DARWIN; then
        stop_macos_app "$app" "$status"
        sleep 1
    else
        kill -- -"$app" 2>/dev/null || kill "$app" 2>/dev/null || true
    fi
    if ! $DARWIN; then
        wait "$app" 2>/dev/null || true
    fi
    # Let the core/sidecar release the fixed SOCKS/HTTP ports before the next
    # launch. Both must be free: a restart that keeps either one produces a
    # confusing bind error in the next profile.
    for _ in $(seq 1 60); do
        if ! python3 - <<'PYPORT' >/dev/null 2>&1
import socket
for port in (10808, 10809):
    sock = socket.socket()
    sock.settimeout(0.2)
    try:
        sock.connect(("127.0.0.1", port))
    except OSError:
        pass
    else:
        raise SystemExit(0)
    finally:
        sock.close()
raise SystemExit(1)
PYPORT
        then
            break
        fi
        sleep 0.2
    done
done

if [[ "${BAMDAD_E2E_CHECK_UNREACHABLE:-}" == "1" ]]; then
    # A dead remote endpoint still lets the core open its local SOCKS port.
    # Regression: the UI must stay not-connected and report the verification
    # failure instead of showing a green Connected bar with upload-only traffic.
    id=xray-dead
    data="$WORK/data-$id"
    if $DARWIN; then
        store="$data/home/Library/Application Support/bamdad/profiles.json"
        mkdir -p "$(dirname "$store")"
    else
        store="$data/bamdad/profiles.json"
        mkdir -p "$(dirname "$store")"
    fi
    BAMDAD_E2E_SELECTED="$id" \
    BAMDAD_E2E_WG_CONF="$WG_CONF" \
    BAMDAD_E2E_OVPN_CONF="$OVPN_CONF" \
        "$STORE_BIN" "$store"

    status="$WORK/status-$id.txt"
    rm -f "$status"
    if $DARWIN; then
        HOME="$data/home" \
        BAMDAD_E2E_STATUS="$status" \
        BAMDAD_PREVIEW_CONNECT=1 \
            "$APP_BIN" >"$WORK/app-$id.log" 2>&1 &
        app=$!
    else
        XDG_DATA_HOME="$data" \
        BAMDAD_E2E_STATUS="$status" \
        BAMDAD_PREVIEW_CONNECT=1 \
            setsid "$APP_BIN" >"$WORK/app-$id.log" 2>&1 &
        app=$!
    fi

    failed=false
    saw_connected=false
    for _ in $(seq 1 150); do
        if grep -q '^connected=true' "$status" 2>/dev/null; then
            saw_connected=true
            break
        fi
        if grep -q '^status=Proxy unreachable' "$status" 2>/dev/null; then
            failed=true
            break
        fi
        if ! kill -0 "$app" 2>/dev/null; then
            break
        fi
        sleep 0.2
    done
    if $failed && ! $saw_connected; then
        # Keep sampling briefly to catch a late green transition.
        for _ in $(seq 1 20); do
            if grep -q '^connected=true' "$status" 2>/dev/null; then
                saw_connected=true
                break
            fi
            sleep 0.2
        done
    fi

    if $DARWIN; then
        stop_macos_app "$app" "$status"
    else
        kill -- -"$app" 2>/dev/null || kill "$app" 2>/dev/null || true
        wait "$app" 2>/dev/null || true
    fi

    if ! $failed || $saw_connected; then
        echo "e2e-ui-unreachable-failed (failed=$failed connected=$saw_connected)" >&2
        cat "$status" 2>/dev/null || true
        cat "$WORK/app-$id.log" >&2 || true
        exit 1
    fi
    if ! grep -q '^connected=false' "$status"; then
        echo "e2e-ui-unreachable-left-connected" >&2
        cat "$status" 2>/dev/null || true
        exit 1
    fi
    echo "e2e-ui-unreachable-ok"
fi

if ! $DARWIN && [[ "${BAMDAD_E2E_CHECK_SYSTEM_PROXY_FAILURE:-}" == "1" ]]; then
    # Default desktop mode configures the OS proxy. If that fails, the core
    # SOCKS listener still works, but normal applications would bypass the VPN;
    # the UI must not stay green.
    id=xray-vless
    data="$WORK/data-system-proxy-fail"
    mkdir -p "$data/bamdad" "$WORK/failbin"
    store="$data/bamdad/profiles.json"
    printf '#!/bin/sh\nexit 1\n' > "$WORK/failbin/gsettings"
    chmod +x "$WORK/failbin/gsettings"
    BAMDAD_E2E_SELECTED="$id" \
    BAMDAD_E2E_SYSTEM_PROXY=1 \
        "$STORE_BIN" "$store"

    status="$WORK/status-system-proxy-fail.txt"
    rm -f "$status"
    PATH="$WORK/failbin:$PATH" \
    XDG_DATA_HOME="$data" \
    BAMDAD_E2E_STATUS="$status" \
    BAMDAD_PREVIEW_CONNECT=1 \
        setsid "$APP_BIN" >"$WORK/app-system-proxy-fail.log" 2>&1 &
    app=$!

    failed=false
    saw_connected=false
    for _ in $(seq 1 150); do
        if grep -q '^connected=true' "$status" 2>/dev/null; then
            saw_connected=true
            break
        fi
        if grep -q '^status=System proxy failed' "$status" 2>/dev/null; then
            failed=true
            break
        fi
        if ! kill -0 "$app" 2>/dev/null; then
            break
        fi
        sleep 0.2
    done
    kill -- -"$app" 2>/dev/null || kill "$app" 2>/dev/null || true
    wait "$app" 2>/dev/null || true
    if ! $failed || $saw_connected || ! grep -q '^connected=false' "$status" 2>/dev/null; then
        echo "e2e-ui-system-proxy-failure-not-detected (failed=$failed connected=$saw_connected)" >&2
        cat "$status" 2>/dev/null || true
        cat "$WORK/app-system-proxy-fail.log" >&2 || true
        exit 1
    fi
    echo "e2e-ui-system-proxy-failure-ok"
fi

if ! $DARWIN && [[ "${BAMDAD_E2E_CHECK_TUNNEL_FAILURE:-}" == "1" ]]; then
    # Tunnel mode must stay Connecting until the helper TUN is live; a helper
    # that exits immediately is a failure, not Connected.
    id=xray-vless
    data="$WORK/data-tunnel-fail"
    mkdir -p "$data/bamdad"
    store="$data/bamdad/profiles.json"
    BAMDAD_E2E_SELECTED="$id" \
    BAMDAD_E2E_TUNNEL=1 \
        "$STORE_BIN" "$store"

    status="$WORK/status-tunnel-fail.txt"
    rm -f "$status"
    XDG_DATA_HOME="$data" \
    BAMDAD_E2E_STATUS="$status" \
    BAMDAD_PREVIEW_CONNECT=1 \
    BAMDAD_TUN_HELPER=/bin/false \
    BAMDAD_TUN2SOCKS="${TUN2SOCKS:-$PWD/target/debug/bamdad-tun2socks}" \
    BAMDAD_TUN_NO_POLKIT=1 \
        setsid "$APP_BIN" >"$WORK/app-tunnel-fail.log" 2>&1 &
    app=$!

    failed=false
    saw_connected=false
    for _ in $(seq 1 150); do
        if grep -q '^connected=true' "$status" 2>/dev/null; then
            saw_connected=true
            break
        fi
        if grep -q '^status=Desktop tunnel failed' "$status" 2>/dev/null; then
            failed=true
            break
        fi
        if ! kill -0 "$app" 2>/dev/null; then
            break
        fi
        sleep 0.2
    done
    kill -- -"$app" 2>/dev/null || kill "$app" 2>/dev/null || true
    wait "$app" 2>/dev/null || true
    if ! $failed || $saw_connected || ! grep -q '^connected=false' "$status" 2>/dev/null; then
        echo "e2e-ui-tunnel-failure-not-detected (failed=$failed connected=$saw_connected)" >&2
        cat "$status" 2>/dev/null || true
        cat "$WORK/app-tunnel-fail.log" >&2 || true
        exit 1
    fi
    echo "e2e-ui-tunnel-failure-ok"
fi

echo "e2e-ui-matrix-ok"
