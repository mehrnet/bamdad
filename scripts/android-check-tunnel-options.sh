#!/usr/bin/env bash
# Shared live checks for Android VPN tunnel options.
#
# Requires the app store to be seeded with:
#   custom_dns: 9.9.9.9
#   bypass_cidrs: 203.0.113.0/24
#
# Call after the tunnel interface is up:
#   check_tunnel_options <output-dir> [destination captured by the tunnel]
# The default destination is a public IP for full tunnels; split protocols
# (IPSec) pass an address inside the routed prefix.

# User-like scenario: default/profile DNS (1.1.1.1), split mode exclude, and a
# large endpoint bypass set (128 /32s). Verifies a bypassed endpoint stays off
# the tunnel while ordinary destinations still enter it.
check_user_like_tunnel_options() {
    local out="$1"
    local dns="1.1.1.1"
    local bypass_ip="198.18.0.1"
    local through_ip="1.1.1.1"

    local dns_ok=false
    for _ in $(seq 1 20); do
        adb shell dumpsys connectivity > "$out/connectivity.txt" 2>&1 || true
        if grep -q "$dns" "$out/connectivity.txt"; then
            dns_ok=true
            break
        fi
        sleep 1
    done
    if ! $dns_ok; then
        echo 'user-dns-missing'
        grep -iE 'DnsAddresses|VPN|tun' "$out/connectivity.txt" | head -40 || true
        return 1
    fi
    echo 'user-dns-ok'

    adb shell ip route get "$bypass_ip" > "$out/route-bypass.txt" 2>&1 || true
    if grep -q 'tun' "$out/route-bypass.txt"; then
        echo 'user-bypass-route-captured-by-tunnel'
        cat "$out/route-bypass.txt" || true
        return 1
    fi
    echo 'user-bypass-route-ok'

    adb shell ip route get "$through_ip" > "$out/route-through.txt" 2>&1 || true
    if ! grep -q 'tun' "$out/route-through.txt"; then
        echo 'user-non-bypass-route-not-in-tunnel'
        cat "$out/route-through.txt" || true
        return 1
    fi
    echo 'user-tunnel-route-ok'
}

check_tunnel_options() {
    local out="$1"
    local dns="9.9.9.9"
    local bypass_ip="203.0.113.9"
    local through_ip="${2:-1.1.1.1}"

    local dns_ok=false
    for _ in $(seq 1 20); do
        adb shell dumpsys connectivity > "$out/connectivity.txt" 2>&1 || true
        if grep -q "$dns" "$out/connectivity.txt"; then
            dns_ok=true
            break
        fi
        sleep 1
    done
    if ! $dns_ok; then
        echo 'custom-dns-missing'
        grep -iE 'DnsAddresses|VPN|tun' "$out/connectivity.txt" | head -40 || true
        return 1
    fi
    echo 'custom-dns-ok'

    adb shell ip route get "$bypass_ip" > "$out/route-bypass.txt" 2>&1 || true
    if grep -q 'tun' "$out/route-bypass.txt"; then
        echo 'bypass-route-captured-by-tunnel'
        cat "$out/route-bypass.txt" || true
        return 1
    fi
    echo 'bypass-route-ok'

    adb shell ip route get "$through_ip" > "$out/route-through.txt" 2>&1 || true
    if ! grep -q 'tun' "$out/route-through.txt"; then
        echo 'non-bypass-route-not-in-tunnel'
        cat "$out/route-through.txt" || true
        adb shell ip route show table all > "$out/routes.txt" 2>&1 || true
        head -80 "$out/routes.txt" || true
        return 1
    fi
    echo 'tunnel-route-ok'
}
