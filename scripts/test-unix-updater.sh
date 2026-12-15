#!/usr/bin/env bash
# Exercise the Linux and macOS detached updater helpers with fake binaries:
# successful transactional replacement, preservation of unrelated files, and
# rollback when the staged binary fails its version check.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
trap 'echo "updater test failed at line $LINENO"; for f in "$WORK"/*status* "$WORK"/*marker*; do [ -f "$f" ] && echo "--- $f" && cat "$f"; done; exit 1' ERR

make_fake() {
    local path="$1"
    local version="$2"
    mkdir -p "$(dirname "$path")"
    cat >"$path" <<EOF
#!/bin/sh
if [ "\${1:-}" = "--version" ]; then
    echo "bamdad $version"
    exit 0
fi
printf '%s\\n' "$version" >"\${MARKER:?}"
exit 0
EOF
    chmod +x "$path"
}

# --- Linux file-level update ---
linux_target="$WORK/linux-target"
linux_stage="$WORK/linux-stage"
mkdir -p "$linux_target/bin" "$linux_stage/bin"
printf 'unrelated\n' >"$linux_target/keep.txt"
make_fake "$linux_target/bamdad" "1.0.0"
make_fake "$linux_target/bin/old-helper" "1.0.0"
make_fake "$linux_stage/bamdad" "2.0.0"
printf 'new helper\n' >"$linux_stage/bin/new-helper"
MARKER="$WORK/linux-marker" STATUS="$WORK/linux-status"
export MARKER STATUS
sleep 0.1 &
old_pid=$!
sh "$ROOT/crates/bamdad-app/update/linux-apply.sh" \
    "$linux_target" "$linux_stage" "bamdad" "2.0.0" "$STATUS" "$old_pid" "$linux_stage"
grep -qx 'ok 2.0.0' "$STATUS"
grep -qx '2.0.0' "$MARKER"
grep -q '2.0.0' <("$linux_target/bamdad" --version)
test -f "$linux_target/keep.txt"
test -f "$linux_target/bin/new-helper"
test ! -e "$linux_stage"

# Roll back when the installed binary reports the wrong version.
linux_stage="$WORK/linux-stage-bad"
mkdir -p "$linux_stage"
make_fake "$linux_stage/bamdad" "9.9.9"
printf 'replacement helper\n' >"$linux_stage/bad-helper"
: >"$WORK/linux-marker"
rm -f "$WORK/linux-status"
sleep 0.1 &
old_pid=$!
STATUS="$WORK/linux-status"
sh "$ROOT/crates/bamdad-app/update/linux-apply.sh" \
    "$linux_target" "$linux_stage" "bamdad" "2.0.0" "$STATUS" "$old_pid" "$linux_stage"
grep -q '^failed 2.0.0:' "$STATUS"
grep -qx '1.0.0' "$WORK/linux-marker"
grep -q '1.0.0' <("$linux_target/bamdad" --version)
test ! -e "$linux_target/bad-helper"
test -f "$linux_target/keep.txt"

# --- macOS app bundle replacement ---
mac_target="$WORK/Bamdad.app"
mac_stage="$WORK/mac-stage/Bamdad.app"
make_fake "$mac_target/Contents/MacOS/bamdad" "1.0.0"
printf 'old resource\n' >"$mac_target/Contents/Resources-old"
make_fake "$mac_stage/Contents/MacOS/bamdad" "2.0.0"
printf 'new resource\n' >"$mac_stage/Contents/Resources-new"
: >"$WORK/mac-marker"
MARKER="$WORK/mac-marker"
export MARKER
sleep 0.1 &
old_pid=$!
sh "$ROOT/crates/bamdad-app/update/macos-apply.sh" \
    "$mac_target" "$mac_stage" "Contents/MacOS/bamdad" "2.0.0" "$WORK/mac-status" "$old_pid" "$WORK/mac-stage" "1"
grep -qx 'ok 2.0.0' "$WORK/mac-status"
grep -qx '2.0.0' "$WORK/mac-marker"
grep -q '2.0.0' <("$mac_target/Contents/MacOS/bamdad" --version)
test -f "$mac_target/Contents/Resources-new"
test ! -e "$mac_target/Contents/Resources-old"
test ! -e "$WORK/mac-stage"

# macOS rollback when the staged bundle version does not match.
mac_stage="$WORK/mac-stage-bad/Bamdad.app"
make_fake "$mac_stage/Contents/MacOS/bamdad" "9.9.9"
printf 'bad resource\n' >"$mac_stage/Contents/Resources-bad"
: >"$WORK/mac-marker"
sleep 0.1 &
old_pid=$!
sh "$ROOT/crates/bamdad-app/update/macos-apply.sh" \
    "$mac_target" "$mac_stage" "Contents/MacOS/bamdad" "2.0.0" "$WORK/mac-status-bad" "$old_pid" "$WORK/mac-stage-bad" "1"
grep -q '^failed 2.0.0:' "$WORK/mac-status-bad"
grep -qx '1.0.0' "$WORK/mac-marker"
grep -q '1.0.0' <("$mac_target/Contents/MacOS/bamdad" --version)
test -f "$mac_target/Contents/Resources-old"
test ! -e "$mac_target/Contents/Resources-bad"

echo "unix updater tests passed"
