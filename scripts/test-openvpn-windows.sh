#!/usr/bin/env bash
# End-to-end Windows smoke for the userspace OpenVPN sidecar.
#
#   scripts/test-openvpn-windows.sh <bamdad-ovpn.exe> <bamdad-ovpn-core.exe>
#
# Runs on a Windows runner in Git Bash as administrator. It installs nothing:
# the caller installs the official OpenVPN server (CI uses Chocolatey) and this
# script generates a throwaway PKI, starts `dev tun` on a local subnet, serves
# HTTP from the server's tunnel address, and drives that HTTP through the
# sidecar's SOCKS5 and HTTP proxies. That exercises the same path the app uses
# on Windows: official OpenVPN 3 core -> Winsock packet bridge -> Go gVisor
# netstack -> local proxies.
set -euo pipefail

# This script passes every host path through cygpath explicitly. Turning off
# MSYS argument rewriting keeps `-subj /CN=...` and URLs intact.
export MSYS_NO_PATHCONV=1
export MSYS2_ARG_CONV_EXCL='*'

BIN="${1:?usage: test-openvpn-windows.sh <bamdad-ovpn.exe> <bamdad-ovpn-core.exe>}"
CORE="${2:?usage: test-openvpn-windows.sh <bamdad-ovpn.exe> <bamdad-ovpn-core.exe>}"

case "$(uname -s)" in
    MINGW* | MSYS* | CYGWIN*) ;;
    *)
        echo 'test-openvpn-windows: this script must run in Git Bash on Windows' >&2
        exit 1
        ;;
esac

OPENVPN="${OPENVPN_BIN:-/c/Program Files/OpenVPN/bin/openvpn.exe}"
OPENSSL="${OPENSSL_BIN:-openssl}"
WORK="${BAMDAD_OVPN_WIN_DIR:-$PWD/target/ovpn-win-smoke}"
PORT="${BAMDAD_OVPN_PORT:-1194}"
HTTP_SERVER_PORT="${BAMDAD_OVPN_HTTP_SERVER_PORT:-8080}"
SOCKS_PORT="${BAMDAD_OVPN_SOCKS_PORT:-18080}"
HTTP_PORT="${BAMDAD_OVPN_HTTP_PORT:-18086}"
STATS_PORT="${BAMDAD_OVPN_STATS_PORT:-18081}"

winpath() {
    if command -v cygpath >/dev/null 2>&1; then
        cygpath -w "$1"
    else
        printf '%s' "$1"
    fi
}

mixpath() {
    if command -v cygpath >/dev/null 2>&1; then
        cygpath -m "$1"
    else
        printf '%s' "$1"
    fi
}

[ -f "$BIN" ] || { echo "sidecar not found: $BIN" >&2; exit 1; }
[ -f "$CORE" ] || { echo "core not found: $CORE" >&2; exit 1; }
[ -x "$OPENVPN" ] || { echo "OpenVPN server not found: $OPENVPN" >&2; exit 1; }
command -v "$OPENSSL" >/dev/null 2>&1 || {
    echo 'openssl not found (Git for Windows ships it in usr/bin)' >&2
    exit 1
}
CURL="${CURL_BIN:-curl.exe}"
command -v "$CURL" >/dev/null 2>&1 || {
    echo 'curl.exe not found' >&2
    exit 1
}
PYTHON="${PYTHON_BIN:-python.exe}"
command -v "$PYTHON" >/dev/null 2>&1 || {
    echo 'python.exe not found' >&2
    exit 1
}
NETSH="${NETSH_BIN:-netsh.exe}"
command -v "$NETSH" >/dev/null 2>&1 || NETSH=/c/Windows/System32/netsh.exe

rm -rf "$WORK"
mkdir -p "$WORK/www"

SIDECAR_PID=""
SERVER_PID=""
HTTP_PID=""
CLEANING=0

cleanup() {
    CLEANING=1
    set +e
    [ -n "$SIDECAR_PID" ] && kill "$SIDECAR_PID" 2>/dev/null
    [ -n "$HTTP_PID" ] && kill "$HTTP_PID" 2>/dev/null
    [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null
    for pid in "$SIDECAR_PID" "$HTTP_PID" "$SERVER_PID"; do
        [ -n "$pid" ] && wait "$pid" 2>/dev/null
    done
}
trap cleanup EXIT
trap '[[ "$CLEANING" == 0 ]] && echo "test-openvpn-windows: command failed: $BASH_COMMAND" >&2' ERR

echo '--- generating a throwaway PKI'
cat > "$WORK/server-ext.cnf" <<'EOF'
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,IP:127.0.0.1
EOF
cat > "$WORK/client-ext.cnf" <<'EOF'
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=clientAuth
EOF

# Git Bash ships an MSYS openssl, but the OpenVPN installer also puts a native
# openssl.exe on PATH. Native builds cannot open `/d/...` POSIX paths, so every
# argument that names a file is passed in Windows form (which MSYS openssl
# understands too).
command -v "$OPENSSL" || true
"$OPENSSL" version || true
echo '--- CA'
"$OPENSSL" req -x509 -newkey rsa:2048 -nodes -sha256 -days 2 \
    -keyout "$(winpath "$WORK/ca.key")" -out "$(winpath "$WORK/ca.crt")" \
    -subj '/CN=Bamdad Test CA'
echo '--- server certificate'
"$OPENSSL" req -newkey rsa:2048 -nodes -sha256 \
    -keyout "$(winpath "$WORK/server.key")" -out "$(winpath "$WORK/server.csr")" \
    -subj '/CN=server'
"$OPENSSL" x509 -req -in "$(winpath "$WORK/server.csr")" \
    -CA "$(winpath "$WORK/ca.crt")" -CAkey "$(winpath "$WORK/ca.key")" \
    -CAcreateserial -out "$(winpath "$WORK/server.crt")" -days 2 -sha256 \
    -extfile "$(winpath "$WORK/server-ext.cnf")"
echo '--- client certificate'
"$OPENSSL" req -newkey rsa:2048 -nodes -sha256 \
    -keyout "$(winpath "$WORK/client.key")" -out "$(winpath "$WORK/client.csr")" \
    -subj '/CN=client'
"$OPENSSL" x509 -req -in "$(winpath "$WORK/client.csr")" \
    -CA "$(winpath "$WORK/ca.crt")" -CAkey "$(winpath "$WORK/ca.key")" \
    -CAcreateserial -out "$(winpath "$WORK/client.crt")" -days 2 -sha256 \
    -extfile "$(winpath "$WORK/client-ext.cnf")"
echo '--- tls-crypt key'
"$OPENVPN" --genkey secret "$(winpath "$WORK/ta.key")" >/dev/null 2>&1 || {
    echo 'could not generate the tls-crypt key' >&2
    exit 1
}

# The server's tun adapter is created on demand. The runner has no firewall
# rules for that adapter, and inbound TCP to 10.8.0.1:8080 would otherwise be
# subject to the public profile.
"$NETSH" advfirewall set allprofiles state off >/dev/null 2>&1 || {
    echo 'could not disable Windows Firewall (needs an elevated runner)' >&2
    exit 1
}

cat > "$WORK/server.ovpn" <<EOF
dev tun
proto udp
port $PORT
topology subnet
server 10.8.0.0 255.255.255.0
ca $(mixpath "$WORK/ca.crt")
cert $(mixpath "$WORK/server.crt")
key $(mixpath "$WORK/server.key")
dh none
ecdh-curve prime256v1
tls-crypt $(mixpath "$WORK/ta.key")
keepalive 10 60
verb 4
EOF
if [[ "${BAMDAD_OVPN_WINDOWS_DRIVER:-}" != "" ]]; then
    echo "windows-driver ${BAMDAD_OVPN_WINDOWS_DRIVER}" >> "$WORK/server.ovpn"
else
    # The installer ships tap-windows6. DCO is the 2.6/2.7 default but its
    # server mode and driver availability vary between releases, and this
    # smoke is about the Bamdad client, not the server's data path.
    echo 'disable-dco' >> "$WORK/server.ovpn"
fi

echo '--- starting the OpenVPN server'
"$OPENVPN" --config "$(winpath "$WORK/server.ovpn")" \
    --log "$(winpath "$WORK/server.log")" &
SERVER_PID=$!

server_ready=false
for _ in $(seq 1 120); do
    if grep -q 'Initialization Sequence Completed' "$WORK/server.log" 2>/dev/null; then
        server_ready=true
        break
    fi
    if grep -qiE 'fatal error|cannot open|options error' "$WORK/server.log" 2>/dev/null; then
        break
    fi
    if ! kill -0 "$SERVER_PID" 2>/dev/null; then
        break
    fi
    sleep 1
done
if ! $server_ready; then
    echo 'openvpn-windows-server-did-not-start' >&2
    cat "$WORK/server.log" 2>/dev/null || true
    exit 1
fi

# The pool route is on-link through the adapter; wait for the address to
# appear so the HTTP server can bind to it.
tunnel_ready=false
for _ in $(seq 1 60); do
    if "$NETSH" interface ipv4 show addresses 2>/dev/null | grep -q '10\.8\.0\.1'; then
        tunnel_ready=true
        break
    fi
    sleep 1
done
if ! $tunnel_ready; then
    echo 'openvpn-windows-tunnel-address-missing' >&2
    "$NETSH" interface ipv4 show addresses 2>/dev/null || true
    cat "$WORK/server.log" 2>/dev/null || true
    exit 1
fi
echo 'openvpn-windows-server-ok'

echo '--- serving HTTP from the server tunnel address'
echo 'bamdad-openvpn-ok' > "$WORK/www/index.html"
"$PYTHON" -m http.server "$HTTP_SERVER_PORT" --bind 10.8.0.1 \
    --directory "$(winpath "$WORK/www")" > "$WORK/http.log" 2>&1 &
HTTP_PID=$!

host_code=""
for _ in $(seq 1 60); do
    host_code=$("$CURL" -sS --max-time 3 -o "$(winpath "$WORK/host-body")" \
        -w '%{http_code}' "http://10.8.0.1:$HTTP_SERVER_PORT/" 2>/dev/null || true)
    [[ "$host_code" == '200' ]] && break
    sleep 1
done
if [[ "$host_code" != '200' ]]; then
    echo "openvpn-windows-server-http-failed: $host_code" >&2
    cat "$WORK/http.log" 2>/dev/null || true
    exit 1
fi

echo '--- connecting through bamdad-ovpn'
cat > "$WORK/client.ovpn" <<EOF
client
dev tun
proto udp
remote 127.0.0.1 $PORT
nobind
persist-key
persist-tun
remote-cert-tls server
data-ciphers AES-256-GCM:AES-128-GCM
verb 4
<ca>
$(cat "$WORK/ca.crt")
</ca>
<cert>
$(cat "$WORK/client.crt")
</cert>
<key>
$(cat "$WORK/client.key")
</key>
<tls-crypt>
$(cat "$WORK/ta.key")
</tls-crypt>
EOF

"$BIN" \
    --core "$(winpath "$CORE")" \
    --config "$(winpath "$WORK/client.ovpn")" \
    --socks-port "$SOCKS_PORT" \
    --http-port "$HTTP_PORT" \
    --stats-port "$STATS_PORT" \
    > "$WORK/sidecar.log" 2>&1 &
SIDECAR_PID=$!

ready=false
for _ in $(seq 1 120); do
    if grep -q '^READY ' "$WORK/sidecar.log" 2>/dev/null; then
        ready=true
        break
    fi
    if ! kill -0 "$SIDECAR_PID" 2>/dev/null; then
        break
    fi
    sleep 1
done
if ! $ready; then
    echo 'openvpn-windows-sidecar-did-not-connect' >&2
    cat "$WORK/sidecar.log" 2>/dev/null || true
    exit 1
fi

socks_code=""
for _ in $(seq 1 30); do
    socks_code=$("$CURL" --socks5 "127.0.0.1:$SOCKS_PORT" --max-time 10 -sS \
        -o "$(winpath "$WORK/socks-body")" -w '%{http_code}' \
        "http://10.8.0.1:$HTTP_SERVER_PORT/" 2>/dev/null || true)
    [[ "$socks_code" == '200' ]] && break
    sleep 1
done
if [[ "$socks_code" != '200' ]]; then
    echo "openvpn-windows-socks-failed: $socks_code" >&2
    cat "$WORK/sidecar.log" 2>/dev/null || true
    exit 1
fi
grep -q 'bamdad-openvpn-ok' "$WORK/socks-body" || {
    echo 'openvpn-windows-socks-body-mismatch' >&2
    cat "$WORK/socks-body" 2>/dev/null || true
    exit 1
}

proxy_code=""
for _ in $(seq 1 30); do
    proxy_code=$("$CURL" --proxy "http://127.0.0.1:$HTTP_PORT" --max-time 10 -sS \
        -o "$(winpath "$WORK/proxy-body")" -w '%{http_code}' \
        "http://10.8.0.1:$HTTP_SERVER_PORT/" 2>/dev/null || true)
    [[ "$proxy_code" == '200' ]] && break
    sleep 1
done
if [[ "$proxy_code" != '200' ]]; then
    echo "openvpn-windows-http-proxy-failed: $proxy_code" >&2
    cat "$WORK/sidecar.log" 2>/dev/null || true
    exit 1
fi
grep -q 'bamdad-openvpn-ok' "$WORK/proxy-body" || {
    echo 'openvpn-windows-http-proxy-body-mismatch' >&2
    cat "$WORK/proxy-body" 2>/dev/null || true
    exit 1
}

stats=$("$CURL" -sS --max-time 5 "http://127.0.0.1:$STATS_PORT/traffic" || true)
"$PYTHON" - "$stats" <<'PYSTATS'
import json
import sys

try:
    data = json.loads(sys.argv[1])
except json.JSONDecodeError:
    raise SystemExit("openvpn-windows-stats-invalid: " + sys.argv[1])
up = int(data.get("up", 0))
down = int(data.get("down", 0))
if down <= 0 or up <= 0:
    raise SystemExit(f"openvpn-windows-stats-empty: up={up} down={down}")
print(f"openvpn-windows-stats-ok (up={up} down={down})")
PYSTATS

echo "openvpn-windows-ok (socks=$socks_code proxy-http=$proxy_code)"
