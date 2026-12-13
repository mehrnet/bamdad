#!/usr/bin/env bash
# Build the userspace WireGuard/AmneziaWG sidecar for the current host.
#
#   scripts/build-desktop-wg.sh <output-dir>
#
# GOOS/GOARCH may be set for cross-compilation. The sidecar uses no cgo, so a
# single binary works on Linux, macOS, and Windows.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:?usage: build-desktop-wg.sh <output-dir>}"
SRC="$ROOT/crates/bamdad-desktop-wg"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

EXT=""
if [[ "${GOOS:-$(go env GOOS)}" == "windows" ]]; then
    EXT=".exe"
fi

(
    cd "$SRC"
    go mod tidy
    # Counter accounting is payload-sensitive; keep the unit test in the build
    # gate so a direction regression cannot ship. Cross-compilation cannot run
    # the target's test binary, so only test when host == target.
    host_goos="$(go env GOHOSTOS)"
    if [[ "${GOOS:-$host_goos}" == "$host_goos" ]]; then
        go test ./...
    fi
    CGO_ENABLED=0 go build -trimpath -ldflags="-s -w" -o "$OUT/bamdad-wg$EXT" .
)

chmod +x "$OUT/bamdad-wg$EXT"
echo "built $OUT/bamdad-wg$EXT"
