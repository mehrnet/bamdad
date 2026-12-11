#!/usr/bin/env bash
# Measure HTTP throughput through the OpenVPN tunnel with the official
# openvpn client (kernel tun) and with the Bamdad userspace netstack, then
# print a comparison table. Both clients talk to the same local OpenVPN server
# and fetch the same file from the server's tunnel address.
#
#   BAMDAD_OVPN_DIR=/tmp/bamdad-ovpn scripts/bench-ovpn-throughput.sh \
#     dist/bamdad-ovpn dist/bamdad-ovpn-core
set -euo pipefail

BIN="${1:?usage: bench-ovpn-throughput.sh <bamdad-ovpn> <bamdad-ovpn-core>}"
CORE="${2:?usage: bench-ovpn-throughput.sh <bamdad-ovpn> <bamdad-ovpn-core>}"
WORK="${BAMDAD_OVPN_DIR:-/tmp/bamdad-ovpn}"
SIZE_MB="${BAMDAD_BENCH_MB:-64}"
HTTP_PORT="${BAMDAD_BENCH_HTTP_PORT:-18000}"
SOCKS_PORT="${BAMDAD_BENCH_SOCKS_PORT:-18080}"
STATS_PORT="${BAMDAD_BENCH_STATS_PORT:-18081}"
RESULT="${BAMDAD_BENCH_RESULT:-/tmp/bamdad-bench-result.json}"
SERVER_IP="10.8.0.1"

if ! command -v curl >/dev/null 2>&1; then
    echo "curl is required" >&2
    exit 1
fi
if ! command -v openvpn >/dev/null 2>&1; then
    echo "openvpn is required for the baseline" >&2
    exit 1
fi

AUTH="$WORK/bench-auth.txt"
printf 'bamdad\novpn-secret\n' > "$AUTH"
chmod 600 "$AUTH"
# The profile has a bare `auth-user-pass`; point it at the file so the
# official client and the sidecar read the same credentials.
sed -e 's|^remote .*|remote 127.0.0.1 1194|' \
    -e "s|^auth-user-pass$|auth-user-pass $AUTH|" \
    "$WORK/client.ovpn" > "$WORK/client-bench.ovpn"

mkdir -p "$WORK/payload"
if [[ ! -f "$WORK/payload/payload.bin" ]] || \
    [[ "$(stat -c %s "$WORK/payload/payload.bin")" != "$((SIZE_MB * 1024 * 1024))" ]]; then
    dd if=/dev/urandom of="$WORK/payload/payload.bin" bs=1M count="$SIZE_MB" status=none
fi

python3 -m http.server "$HTTP_PORT" --directory "$WORK/payload" \
    --bind 0.0.0.0 >"$WORK/http.log" 2>&1 &
HTTP_PID=$!
cleanup() {
    kill "$HTTP_PID" 2>/dev/null || true
    sudo pkill -f 'openvpn --config .*client-bench' 2>/dev/null || true
    if [[ -n "${SIDECAR:-}" ]]; then
        kill "$SIDECAR" 2>/dev/null || true
        wait "$SIDECAR" 2>/dev/null || true
    fi
}
trap cleanup EXIT
sleep 1

measure() {
    local label="$1"
    shift
    local bytes speed
    bytes=$(curl "$@" --max-time 180 -sS -o /dev/null -w '%{size_download}' \
        "http://$SERVER_IP:$HTTP_PORT/payload.bin")
    speed=$(curl "$@" --max-time 180 -sS -o /dev/null -w '%{speed_download}' \
        "http://$SERVER_IP:$HTTP_PORT/payload.bin")
    python3 - "$label" "$bytes" "$speed" <<'PY'
import json, sys
label, bytes_, speed = sys.argv[1], int(sys.argv[2]), float(sys.argv[3])
if bytes_ <= 0:
    raise SystemExit(f"bench-failed: {label} downloaded 0 bytes")
print(json.dumps({"label": label, "mbps": speed * 8 / 1_000_000,
                  "mb_per_sec": speed / 1_000_000, "bytes": bytes_}))
PY
}

run_official() {
    local label="$1"
    shift
    local log="$WORK/${label}.log"
    sudo openvpn --config "$WORK/client-bench.ovpn" \
        --daemon --log "$log" --writepid "$WORK/${label}.pid" "$@" \
        >/dev/null 2>&1
    local ready=false
    for _ in $(seq 1 60); do
        if sudo grep -q 'Initialization Sequence Completed' "$log" 2>/dev/null; then
            ready=true
            break
        fi
        sleep 1
    done
    if $ready; then
        measure "$label" 2>/dev/null || true
    else
        echo "official client did not connect: $label" >&2
        sudo cat "$log" >&2 || true
    fi
    sudo pkill -f 'openvpn --config .*client-bench' 2>/dev/null || true
    sleep 2
}

# DCO is the kernel data-channel path OpenVPN 2.6+ prefers. Also measure the
# classic userspace kernel-TUN path so the netstack comparison is not skewed
# by in-kernel crypto.
OFFICIAL_DCO="$(run_official official-openvpn-dco)"
OFFICIAL_JSON="$(run_official official-openvpn-kernel-tun --disable-dco)"

"$BIN" --core "$CORE" --config "$WORK/client-bench.ovpn" \
    --auth-file "$AUTH" --socks-port "$SOCKS_PORT" --stats-port "$STATS_PORT" \
    >"$WORK/sidecar-bench.log" 2>&1 &
SIDECAR=$!
ready=false
for _ in $(seq 1 120); do
    if grep -q '^READY ' "$WORK/sidecar-bench.log" 2>/dev/null; then
        ready=true
        break
    fi
    if ! kill -0 "$SIDECAR" 2>/dev/null; then
        break
    fi
    sleep 1
done
if ! $ready; then
    echo "bamdad sidecar did not become ready" >&2
    cat "$WORK/sidecar-bench.log" >&2 || true
    exit 1
fi
BAMDAD_JSON=$(measure "bamdad-userspace-netstack" --socks5 "127.0.0.1:$SOCKS_PORT")

python3 - "$OFFICIAL_DCO" "$OFFICIAL_JSON" "$BAMDAD_JSON" "$RESULT" <<'PY'
import json, sys
rows = []
for value in sys.argv[1:4]:
    if value:
        rows.append(json.loads(value))
if not rows:
    raise SystemExit("no benchmark rows")
with open(sys.argv[3], "w") as handle:
    json.dump(rows, handle, indent=2)
print("\n| client | throughput | MB/s |")
print("| --- | ---: | ---: |")
for row in rows:
    print(f"| {row['label']} | {row['mbps']:.1f} Mbit/s | {row['mb_per_sec']:.1f} |")
print()
PY
sudo chmod 644 "$WORK"/official-*.log "$WORK"/official-*.pid 2>/dev/null || true
chmod 644 "$WORK/sidecar-bench.log" 2>/dev/null || true
echo "bench result: $RESULT"
