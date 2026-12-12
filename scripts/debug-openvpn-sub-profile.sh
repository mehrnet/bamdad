#!/usr/bin/env bash
# Reproduce a profile-specific OpenVPN sidecar crash without a server.
#
#   scripts/debug-openvpn-sub-profile.sh <bamdad-ovpn> <core> <subscription-url> [work-dir]
#
# Downloads the subscription's base64 link list, extracts the first ovpn://
# node, and runs the sidecar against a set of profile variants. Only the
# startup path is exercised: the remote points at a closed local port, so a
# healthy core reaches the connect banner and retries instead of crashing.
#
# Prints one line per variant with the observed crash/banner state.
set -uo pipefail

BIN="${1:?usage: debug-openvpn-sub-profile.sh <bamdad-ovpn> <core> <sub-url> [work-dir]}"
CORE="${2:?usage: debug-openvpn-sub-profile.sh <bamdad-ovpn> <core> <sub-url> [work-dir]}"
SUB="${3:?usage: debug-openvpn-sub-profile.sh <bamdad-ovpn> <core> <sub-url> [work-dir]}"
WORK="${4:-$PWD/target/ovpn-sub-debug}"

WIN=0
case "$(uname -s)" in
    MINGW* | MSYS* | CYGWIN*) WIN=1 ;;
esac

PY=python3
command -v "$PY" >/dev/null 2>&1 || PY=python
command -v "$PY" >/dev/null 2>&1 || {
    echo 'python not found' >&2
    exit 1
}

winpath() {
    if [ "$WIN" = 1 ] && command -v cygpath >/dev/null 2>&1; then
        cygpath -w "$1"
    else
        printf '%s' "$1"
    fi
}

rm -rf "$WORK"
mkdir -p "$WORK"

echo "--- fetching subscription"
if ! curl -fsS --max-time 30 "$SUB?format=base64" -o "$WORK/sub.b64"; then
    echo 'subscription fetch failed' >&2
    exit 1
fi

"$PY" - "$WORK" <<'PYEOF'
import base64
import os
import re
import sys

work = sys.argv[1]
raw = open(os.path.join(work, 'sub.b64'), 'rb').read()
text = base64.b64decode(raw + b'=' * (-len(raw) % 4)).decode('utf-8', 'replace')
ovpn = next((line for line in text.splitlines() if line.startswith('ovpn://')), None)
if not ovpn:
    raise SystemExit('no ovpn:// node in the subscription')
rest = ovpn[len('ovpn://'):]
body, _, _fragment = rest.partition('#')
payload, _, _query = body.partition('?')
profile = base64.b64decode(payload + '=' * (-len(payload) % 4)).decode('utf-8', 'replace')
open(os.path.join(work, 'panel.ovpn'), 'w', encoding='utf-8', newline='').write(profile)

def variant(name, text):
    open(os.path.join(work, name), 'w', encoding='utf-8', newline='').write(text)

# Same profile, but the remote points at a closed local port. The crash we are
# chasing happens during profile evaluation, before any network I/O.
local = re.sub(r'(?m)^remote .*$', 'remote 127.0.0.1 1443', profile)
variant('panel-local.ovpn', local)
variant('panel-local-nonl.ovpn', local.rstrip('\n'))
variant('panel-noverify.ovpn', '\n'.join(
    line for line in local.splitlines() if not line.startswith('verify-x509-name')
) + '\n')
variant('panel-udp.ovpn', local.replace('proto tcp', 'proto udp'))

def strip_block(text, tag):
    return re.sub(r'<%s>.*?</%s>\s*' % (tag, tag), '', text, flags=re.S)

variant('panel-nocert.ovpn', strip_block(local, 'cert'))
variant('panel-nokey.ovpn', strip_block(local, 'key'))
variant('panel-nocrypt.ovpn', strip_block(local, 'tls-crypt'))
variant('panel-noinline.ovpn', strip_block(strip_block(local, 'ca'), 'tls-crypt'))
variant('panel-onlyclient.ovpn', 'client\ndev tun\nproto tcp\nremote 127.0.0.1 1443\n')
variant('panel-crlf.ovpn', local.replace('\n', '\r\n'))

# Auth file in the same shape the app writes: username, empty password.
open(os.path.join(work, 'auth.txt'), 'w', encoding='utf-8', newline='').write('u2\n\n')
print('profile bytes', len(profile), 'has verify', 'verify-x509-name' in profile)
PYEOF

if [ ! -f "$WORK/panel-local.ovpn" ]; then
    echo 'could not build profile variants' >&2
    exit 1
fi

run_variant() {
    label="$1"
    config="$2"
    shift 2
    log="$WORK/$label.log"
    "$BIN" --core "$(winpath "$CORE")" --config "$(winpath "$WORK/$config")" \
        --socks-port 0 --stats-port 0 "$@" >"$log" 2>&1 &
    pid=$!
    # A crash exits in well under a second; a healthy core keeps retrying.
    for _ in $(seq 1 20); do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.1
    done
    sleep 2
    kill "$pid" 2>/dev/null
    wait "$pid" 2>/dev/null
    banner=no
    events=no
    crash=no
    grep -q 'OpenVPN core [0-9]' "$log" 2>/dev/null && banner=yes
    grep -q 'OpenVPN event' "$log" 2>/dev/null && events=yes
    if grep -qiE 'access violation|0xc0000005|signal: 11|Segmentation|exit status 139' "$log" 2>/dev/null; then
        crash=yes
    fi
    echo "variant=$label config=$config banner=$banner events=$events crash=$crash"
    if [ "$crash" = yes ]; then
        grep -iaE 'core exited|access violation|signal:|exit status|OpenVPN event' "$log" \
            | tail -6 | sed 's/^/    /'
    fi
}

echo "--- running variants"
run_variant panel panel.ovpn
run_variant panel-local panel-local.ovpn
run_variant panel-local-nonl panel-local-nonl.ovpn
run_variant panel-noverify panel-noverify.ovpn
run_variant panel-udp panel-udp.ovpn
run_variant panel-nocert panel-nocert.ovpn
run_variant panel-nokey panel-nokey.ovpn
run_variant panel-nocrypt panel-nocrypt.ovpn
run_variant panel-noinline panel-noinline.ovpn
run_variant panel-onlyclient panel-onlyclient.ovpn
run_variant panel-crlf panel-crlf.ovpn
run_variant panel-auth panel-local.ovpn --auth-file "$(winpath "$WORK/auth.txt")"
run_variant panel-auth-user panel-local.ovpn --auth-user u2 --auth-pass ''
