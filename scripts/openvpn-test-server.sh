#!/usr/bin/env bash
# Start an OpenVPN server on the CI host for the Android OpenVPN smoke test.
# The emulator reaches it at 10.0.2.2:1194 (host loopback).
set -euo pipefail

WORK=${BAMDAD_OVPN_DIR:-/tmp/bamdad-ovpn}
PORT=${BAMDAD_OVPN_PORT:-1194}
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

sudo apt-get update -qq
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq openvpn easy-rsa >/dev/null

# Make sure a tun device exists on the runner.
if [[ ! -c /dev/net/tun ]]; then
  sudo modprobe tun || true
  sudo mkdir -p /dev/net
  sudo mknod /dev/net/tun c 10 200 || true
  sudo chmod 666 /dev/net/tun
fi

rm -rf "$WORK"
mkdir -p "$WORK"
echo "Creating easy-rsa PKI in $WORK"
make-cadir "$WORK/easy-rsa"
cd "$WORK/easy-rsa"
mkdir -p "$WORK/tmp"
TMP_OPT="--tmp-dir=$WORK/tmp"

./easyrsa --batch "$TMP_OPT" init-pki
./easyrsa --batch "$TMP_OPT" --req-cn=bamdad-test build-ca nopass
./easyrsa --batch "$TMP_OPT" --req-cn=server gen-req server nopass
./easyrsa --batch "$TMP_OPT" sign-req server server
./easyrsa --batch "$TMP_OPT" --req-cn=client gen-req client nopass
./easyrsa --batch "$TMP_OPT" sign-req client client

if ! openvpn --genkey secret "$WORK/ta.key" 2>/dev/null; then
  openvpn --genkey --secret "$WORK/ta.key"
fi

PKI="$WORK/easy-rsa/pki"

cat > "$WORK/check-auth.sh" <<'SCRIPT'
#!/bin/sh
user=$(sed -n '1p' "$1")
pass=$(sed -n '2p' "$1")
[ "$user" = "bamdad" ] && [ "$pass" = "ovpn-secret" ]
SCRIPT
chmod 755 "$WORK/check-auth.sh"

cat > "$WORK/server.conf" <<EOF
port $PORT
proto udp
dev tun
# OpenVPN 2.7 defaults to DCO on Linux; the userspace client test only needs a
# plain tun server, and DCO initialization on runners can take half a minute.
disable-dco
topology subnet
ca $PKI/ca.crt
cert $PKI/issued/server.crt
key $PKI/private/server.key
dh none
ecdh-curve prime256v1
tls-crypt $WORK/ta.key
script-security 3
auth-user-pass-verify $WORK/check-auth.sh via-file
server 10.8.0.0 255.255.255.0
push "redirect-gateway def1 bypass-dhcp"
push "dhcp-option DNS 1.1.1.1"
keepalive 10 60
# Exercise the TLS key exporter on every client: a rekey every 10 s would hit
# the aead-epoch key-export path that mbedTLS cannot provide.
reneg-sec ${BAMDAD_OVPN_RENEG:-10}
persist-key
persist-tun
verb 3
EOF

{
  cat <<EOF
client
dev tun
proto udp
remote 10.0.2.2 $PORT
resolv-retry infinite
nobind
persist-key
persist-tun
remote-cert-tls server
auth-user-pass
verb 3
data-ciphers AES-256-GCM:AES-128-GCM
<ca>
EOF
  cat "$PKI/ca.crt"
  echo '</ca>'
  echo '<cert>'
  cat "$PKI/issued/client.crt"
  echo '</cert>'
  echo '<key>'
  cat "$PKI/private/client.key"
  echo '</key>'
  echo '<tls-crypt>'
  cat "$WORK/ta.key"
  echo '</tls-crypt>'
} > "$WORK/client.ovpn"
# Same client, but TCP: lets the reconnect smoke drop a live transport.
sed -e 's/^proto udp$/proto tcp/' \
    -e "s/^remote 10.0.2.2 $PORT$/remote 10.0.2.2 443/" \
    "$WORK/client.ovpn" > "$WORK/client-tcp.ovpn"
# Native-TUN smoke: the helper owns 10.255.0.2, so the server pool must hand
# out that subnet and the client config points at the native server.
sed -e "s/^remote .*/remote 10.0.2.2 1195/" \
    "$WORK/client.ovpn" > "$WORK/client-native.ovpn"

# NAT the tunnel so the emulator can reach the internet and the app can
# discover its public exit address. GitHub runners can have a restrictive
# FORWARD policy, so allow the tunnel explicitly.
sudo sysctl -w net.ipv4.ip_forward=1 >/dev/null
sudo iptables -P FORWARD ACCEPT || true
sudo iptables -C FORWARD -s 10.8.0.0/24 -j ACCEPT 2>/dev/null \
  || sudo iptables -I FORWARD -s 10.8.0.0/24 -j ACCEPT
sudo iptables -C FORWARD -d 10.8.0.0/24 -j ACCEPT 2>/dev/null \
  || sudo iptables -I FORWARD -d 10.8.0.0/24 -j ACCEPT
sudo iptables -t nat -C POSTROUTING -s 10.8.0.0/24 -j MASQUERADE 2>/dev/null \
  || sudo iptables -t nat -A POSTROUTING -s 10.8.0.0/24 -j MASQUERADE
sudo sysctl net.ipv4.ip_forward
sudo iptables -t nat -L POSTROUTING -n -v
sudo iptables -L FORWARD -n -v

tcp_ready=true
tcp_server_port=443
if [[ -n "${BAMDAD_OVPN_TCP_IDLE_TIMEOUT:-}" ]]; then
  # Keep the OpenVPN TCP listener off the public port and put a short
  # idle-timeout proxy in front of it, emulating mobile carriers/firewalls
  # that drop an otherwise healthy transport when the client is quiet.
  tcp_server_port=4443
fi
tcp_proxy_ready=true
if [[ "${BAMDAD_OVPN_TCP:-1}" == "1" ]]; then
  # Bind only the host loopback alias the emulator maps 10.0.2.2 to. GitHub
  # runners can have an outbound-proxy listener on 127.0.0.2:443, which makes
  # a wildcard 0.0.0.0:443 bind fail with EADDRINUSE.
  sed -e "s/^port .*/port $tcp_server_port\nlocal 127.0.0.1/" -e 's/^proto .*/proto tcp/' \
      -e 's/^dev tun.*/dev tun1/' \
      -e 's#^server .*#server 10.9.0.0 255.255.255.0#' \
      "$WORK/server.conf" > "$WORK/server-tcp.conf"

  sudo iptables -C FORWARD -s 10.9.0.0/24 -j ACCEPT 2>/dev/null \
    || sudo iptables -I FORWARD -s 10.9.0.0/24 -j ACCEPT
  sudo iptables -C FORWARD -d 10.9.0.0/24 -j ACCEPT 2>/dev/null \
    || sudo iptables -I FORWARD -d 10.9.0.0/24 -j ACCEPT
  sudo iptables -t nat -C POSTROUTING -s 10.9.0.0/24 -j MASQUERADE 2>/dev/null \
    || sudo iptables -t nat -A POSTROUTING -s 10.9.0.0/24 -j MASQUERADE

  tcp_ready=false
fi

native_ready=true
if [[ "${BAMDAD_OVPN_NATIVE:-0}" == "1" ]]; then
  sed -e 's/^port .*/port 1195/' \
      -e 's/^dev tun.*/dev tun3/' \
      -e 's#^server .*#server 10.255.0.0 255.255.255.0#' \
      "$WORK/server.conf" > "$WORK/server-native.conf"

  sudo iptables -C FORWARD -s 10.255.0.0/24 -j ACCEPT 2>/dev/null \
    || sudo iptables -I FORWARD -s 10.255.0.0/24 -j ACCEPT
  sudo iptables -C FORWARD -d 10.255.0.0/24 -j ACCEPT 2>/dev/null \
    || sudo iptables -I FORWARD -d 10.255.0.0/24 -j ACCEPT
  sudo iptables -t nat -C POSTROUTING -s 10.255.0.0/24 -j MASQUERADE 2>/dev/null \
    || sudo iptables -t nat -A POSTROUTING -s 10.255.0.0/24 -j MASQUERADE

  native_ready=false
fi

sudo openvpn --config "$WORK/server.conf" --daemon --log "$WORK/server.log" \
  --writepid "$WORK/server.pid"
if [[ "${BAMDAD_OVPN_TCP:-1}" == "1" ]]; then
  sudo openvpn --config "$WORK/server-tcp.conf" --daemon --log "$WORK/server-tcp.log" \
    --writepid "$WORK/server-tcp.pid"
fi
if [[ -n "${BAMDAD_OVPN_TCP_IDLE_TIMEOUT:-}" ]]; then
  sudo python3 "$SCRIPT_DIR/openvpn-idle-proxy.py" \
    --listen-port 443 --target-port "$tcp_server_port" \
    --idle-timeout "$BAMDAD_OVPN_TCP_IDLE_TIMEOUT" \
    > "$WORK/tcp-proxy.log" 2>&1 &
  echo $! > "$WORK/tcp-proxy.pid"
  tcp_proxy_ready=false
fi
if [[ "${BAMDAD_OVPN_NATIVE:-0}" == "1" ]]; then
  sudo openvpn --config "$WORK/server-native.conf" --daemon \
    --log "$WORK/server-native.log" --writepid "$WORK/server-native.pid"
fi

udp_ready=false
for _ in $(seq 1 90); do
  sudo grep -q 'Initialization Sequence Completed' "$WORK/server.log" 2>/dev/null && udp_ready=true
  if [[ "${BAMDAD_OVPN_TCP:-1}" == "1" ]]; then
    sudo grep -q 'Initialization Sequence Completed' "$WORK/server-tcp.log" 2>/dev/null && tcp_ready=true
    if [[ -n "${BAMDAD_OVPN_TCP_IDLE_TIMEOUT:-}" ]] \
      && ss -ltn "sport = :443" 2>/dev/null | grep -q LISTEN; then
      tcp_proxy_ready=true
    fi
  fi
  if [[ "${BAMDAD_OVPN_NATIVE:-0}" == "1" ]]; then
    sudo grep -q 'Initialization Sequence Completed' "$WORK/server-native.log" 2>/dev/null && native_ready=true
  fi
  if $udp_ready && $tcp_ready && $native_ready && $tcp_proxy_ready; then
    echo "OpenVPN test servers ready (udp/$PORT, tcp/443, native/1195)"
    exit 0
  fi
  sleep 1
done

echo "OpenVPN server failed to start (udp=$udp_ready tcp=$tcp_ready tcp_proxy=$tcp_proxy_ready native=$native_ready)" >&2
sudo cat "$WORK/server.log" >&2 || true
if [[ -f "$WORK/server-tcp.log" ]]; then
  echo "--- server-tcp.log ---" >&2
  sudo cat "$WORK/server-tcp.log" >&2 || true
fi
sudo ss -ltnup 2>&1 | head -40 >&2 || true
exit 1
