#!/usr/bin/env bash
# Start local Xray and sing-box servers for the protocol/core e2e matrix.
#
#   XRAY_BIN=... SINGBOX_BIN=... scripts/e2e-proxy-servers.sh
#
# Each server exposes VLESS, VMess, Trojan and Shadowsocks on its own port.
# The client matrix uses the same UUID/password constants below.
set -euo pipefail

XRAY_BIN="${XRAY_BIN:?set XRAY_BIN}"
SINGBOX_BIN="${SINGBOX_BIN:?set SINGBOX_BIN}"
DIR="${BAMDAD_E2E_DIR:-/tmp/bamdad-e2e}"
case "$(uname -s)" in
    MINGW* | MSYS* | CYGWIN*)
        # JSON configs are read by native Windows binaries, which do not
        # understand Git Bash's /d/... paths.
        DIR_NATIVE="$(cygpath -m "$DIR" 2>/dev/null || printf '%s' "$DIR")"
        ;;
    *) DIR_NATIVE="$DIR" ;;
esac
UUID="11111111-2222-3333-4444-555555555555"
PASSWORD="bamdad-e2e-pass"

rm -rf "$DIR"
mkdir -p "$DIR"

# Self-signed test certificate for the TLS WebSocket test. The Xray client pins
# the leaf hash via `pcs=` so both old and new Xray TLS verification accept it.
# The fixture avoids depending on a working OpenSSL config on Windows runners.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cp "$SCRIPT_DIR/testdata/trojan-wss.crt" "$DIR/trojan-wss.crt"
cp "$SCRIPT_DIR/testdata/trojan-wss.key" "$DIR/trojan-wss.key"
cp "$SCRIPT_DIR/testdata/trojan-wss.sha256" "$DIR/trojan-wss.sha256"
test -s "$DIR/trojan-wss.sha256"

cat > "$DIR/xray-server.json" <<JSON
{
  "log": { "loglevel": "warning" },
  "inbounds": [
    {
      "tag": "vless",
      "listen": "0.0.0.0",
      "port": 11443,
      "protocol": "vless",
      "settings": { "clients": [ { "id": "$UUID" } ], "decryption": "none" },
      "streamSettings": { "network": "tcp", "security": "none" }
    },
    {
      "tag": "vmess",
      "listen": "0.0.0.0",
      "port": 12443,
      "protocol": "vmess",
      "settings": { "clients": [ { "id": "$UUID", "alterId": 0 } ] },
      "streamSettings": { "network": "tcp", "security": "none" }
    },
    {
      "tag": "trojan",
      "listen": "0.0.0.0",
      "port": 13443,
      "protocol": "trojan",
      "settings": { "clients": [ { "password": "$PASSWORD" } ] },
      "streamSettings": { "network": "tcp", "security": "none" }
    },
    {
      "tag": "ss",
      "listen": "0.0.0.0",
      "port": 14443,
      "protocol": "shadowsocks",
      "settings": { "method": "aes-256-gcm", "password": "$PASSWORD", "network": "tcp,udp" }
    },
    {
      "tag": "trojan-ws",
      "listen": "0.0.0.0",
      "port": 19443,
      "protocol": "trojan",
      "settings": { "clients": [ { "password": "$PASSWORD" } ] },
      "streamSettings": {
        "network": "ws",
        "security": "none",
        "wsSettings": { "path": "/trojan-ws?ed=2048" }
      }
    },
    {
      "tag": "trojan-wss",
      "listen": "0.0.0.0",
      "port": 21443,
      "protocol": "trojan",
      "settings": { "clients": [ { "password": "$PASSWORD" } ] },
      "streamSettings": {
        "network": "ws",
        "security": "tls",
        "tlsSettings": {
          "certificates": [{
            "certificateFile": "$DIR_NATIVE/trojan-wss.crt",
            "keyFile": "$DIR_NATIVE/trojan-wss.key"
          }]
        },
        "wsSettings": { "path": "/trojan-wss?ed=2048" }
      }
    }
  ],
  "outbounds": [ { "tag": "direct", "protocol": "freedom" } ]
}
JSON

cat > "$DIR/singbox-server.json" <<JSON
{
  "log": { "level": "warn" },
  "inbounds": [
    {
      "type": "vless",
      "tag": "vless",
      "listen": "0.0.0.0",
      "listen_port": 15443,
      "users": [ { "uuid": "$UUID" } ]
    },
    {
      "type": "vmess",
      "tag": "vmess",
      "listen": "0.0.0.0",
      "listen_port": 16443,
      "users": [ { "uuid": "$UUID", "alterId": 0 } ]
    },
    {
      "type": "trojan",
      "tag": "trojan",
      "listen": "0.0.0.0",
      "listen_port": 17443,
      "users": [ { "password": "$PASSWORD" } ]
    },
    {
      "type": "shadowsocks",
      "tag": "ss",
      "listen": "0.0.0.0",
      "listen_port": 18443,
      "method": "aes-256-gcm",
      "password": "$PASSWORD"
    },
    {
      "type": "trojan",
      "tag": "trojan-ws",
      "listen": "0.0.0.0",
      "listen_port": 23443,
      "users": [ { "password": "$PASSWORD" } ],
      "transport": {
        "type": "ws",
        "path": "/trojan-ws",
        "max_early_data": 2048,
        "early_data_header_name": "Sec-WebSocket-Protocol"
      }
    },
    {
      "type": "trojan",
      "tag": "trojan-wss",
      "listen": "0.0.0.0",
      "listen_port": 25443,
      "users": [ { "password": "$PASSWORD" } ],
      "tls": {
        "enabled": true,
        "certificate_path": "$DIR_NATIVE/trojan-wss.crt",
        "key_path": "$DIR_NATIVE/trojan-wss.key"
      },
      "transport": {
        "type": "ws",
        "path": "/trojan-wss",
        "max_early_data": 2048,
        "early_data_header_name": "Sec-WebSocket-Protocol"
      }
    }
  ],
  "outbounds": [ { "type": "direct", "tag": "direct" } ],
  "route": { "final": "direct" }
}
JSON

"$XRAY_BIN" run -c "$DIR_NATIVE/xray-server.json" >"$DIR/xray.log" 2>&1 &
echo $! > "$DIR/xray.pid"
"$SINGBOX_BIN" run -c "$DIR_NATIVE/singbox-server.json" >"$DIR/singbox.log" 2>&1 &
echo $! > "$DIR/singbox.pid"

wait_listen() {
    local port="$1" name="$2"
    for _ in $(seq 1 100); do
        if command -v lsof >/dev/null 2>&1; then
            if lsof -nP -iTCP:"$port" -sTCP:LISTEN >/dev/null 2>&1; then
                return 0
            fi
        elif command -v ss >/dev/null 2>&1; then
            if ss -ltn "sport = :$port" 2>/dev/null | grep -q LISTEN; then
                return 0
            fi
        elif command -v powershell >/dev/null 2>&1 || command -v powershell.exe >/dev/null 2>&1; then
            local ps="powershell"
            command -v powershell >/dev/null 2>&1 || ps="powershell.exe"
            if "$ps" -NoProfile -NonInteractive -Command \
                "if (Get-NetTCPConnection -State Listen -LocalPort $port -ErrorAction SilentlyContinue) { exit 0 } else { exit 1 }" \
                >/dev/null 2>&1; then
                return 0
            fi
        fi
        sleep 0.2
    done
    echo "$name did not listen on $port" >&2
    return 1
}

# Do not readiness-probe with a bare TCP connection. Xray's VMess inbound can
# keep a half-open handshake from such a probe in its accept path, which then
# stalls every real VMess client for the rest of the job. Inspect the listening
# sockets instead.
for port in 11443 12443 13443 14443 19443 21443; do
    wait_listen "$port" "e2e xray server" || {
        cat "$DIR/xray.log" >&2 || true
        exit 1
    }
done
for port in 15443 16443 17443 18443 23443 25443; do
    wait_listen "$port" "e2e sing-box server" || {
        cat "$DIR/singbox.log" >&2 || true
        exit 1
    }
done

echo "e2e proxy servers ready (xray 11443-21443, sing-box 15443-25443)"
