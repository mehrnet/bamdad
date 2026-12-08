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
DESKTOP_CONF="$WORK/client.conf"
sed -e 's/^Endpoint = 10\.0\.2\.2:/Endpoint = 127.0.0.1:/' "$CONF" > "$DESKTOP_CONF"
trap 'rm -rf "$WORK"; kill "$PID" 2>/dev/null || true' EXIT

"$BIN" --config "$DESKTOP_CONF" --socks-port 0 --stats-port 0 > "$LOG" 2>&1 &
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

curl -fsS --max-time 5 "http://127.0.0.1:$STATS/traffic" | grep -q '"up"' || {
    echo 'desktop-wg-stats-failed' >&2
    exit 1
}

echo "desktop-wg-ok socks=$SOCKS stats=$STATS http=$CODE"
