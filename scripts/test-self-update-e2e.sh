#!/usr/bin/env bash
# Full desktop self-update smoke for Linux and macOS. Runs the real updater
# handoff from an extracted release package against a real staged binary and
# checks success, post-swap rollback, and refusal of a corrupted staged binary.
#
#   scripts/test-self-update-e2e.sh <linux|macos> <target> <new-binary> <version> <work>
set -euo pipefail

PLATFORM="${1:?usage: test-self-update-e2e.sh <linux|macos> <target> <binary> <version> <work>}"
TARGET="${2:?missing target}"
NEW_BIN="${3:?missing new binary}"
VERSION="${4:?missing version}"
WORK="${5:?missing work directory}"
TARGET="$(cd "$TARGET" && pwd)"
NEW_BIN="$(cd "$(dirname "$NEW_BIN")" && pwd)/$(basename "$NEW_BIN")"

case "$PLATFORM" in
linux)
    LAUNCHER="$TARGET/bamdad"
    RESULT_ROOT="$WORK/data"
    RESULT_FILE="$RESULT_ROOT/bamdad/updates/last-result"
    LOG_FILE="$RESULT_ROOT/bamdad/updates/update-apply.log"
    ;;
macos)
    LAUNCHER="$TARGET/Contents/MacOS/bamdad"
    RESULT_ROOT="$WORK/home"
    RESULT_FILE="$RESULT_ROOT/Library/Application Support/bamdad/updates/last-result"
    LOG_FILE="$RESULT_ROOT/Library/Application Support/bamdad/updates/update-apply.log"
    ;;
*)
    echo "unknown platform: $PLATFORM" >&2
    exit 1
    ;;
esac

rm -rf "$WORK/data" "$WORK/home" "$WORK/stage" "$WORK/bad-stage" "$WORK/corrupt-stage" "$WORK/asset.tar.gz" "$WORK/bad.tar.gz" "$WORK/corrupt.tar.gz"
mkdir -p "$RESULT_ROOT" "$WORK/home" "$WORK/stage" "$WORK/bad-stage" "$WORK/corrupt-stage"
if [[ "$PLATFORM" == macos ]]; then
    mkdir -p "$WORK/stage/Bamdad.app/Contents/MacOS" "$WORK/stage/Bamdad.app/Contents/Resources"
    mkdir -p "$WORK/bad-stage/Bamdad.app/Contents/MacOS" "$WORK/bad-stage/Bamdad.app/Contents/Resources"
    mkdir -p "$WORK/corrupt-stage/Bamdad.app/Contents/MacOS" "$WORK/corrupt-stage/Bamdad.app/Contents/Resources"
    STAGE_LAUNCH="$WORK/stage/Bamdad.app/Contents/MacOS/bamdad"
    BAD_LAUNCH="$WORK/bad-stage/Bamdad.app/Contents/MacOS/bamdad"
    CORRUPT_LAUNCH="$WORK/corrupt-stage/Bamdad.app/Contents/MacOS/bamdad"
    STAGE_TREE="$WORK/stage/Bamdad.app"
    BAD_TREE="$WORK/bad-stage/Bamdad.app"
    CORRUPT_TREE="$WORK/corrupt-stage/Bamdad.app"
else
    STAGE_LAUNCH="$WORK/stage/bamdad"
    BAD_LAUNCH="$WORK/bad-stage/bamdad"
    CORRUPT_LAUNCH="$WORK/corrupt-stage/bamdad"
    STAGE_TREE="$WORK/stage"
    BAD_TREE="$WORK/bad-stage"
    CORRUPT_TREE="$WORK/corrupt-stage"
fi

# Install the current updater binary into the real release layout so the
# handoff, helper scripts and path derivation all come from current code.
cp "$NEW_BIN" "$LAUNCHER"
chmod +x "$LAUNCHER"
if [[ "$PLATFORM" == macos ]]; then
    codesign --force --sign - "$LAUNCHER" >/dev/null 2>&1 || true
    codesign --force --deep --sign - "$TARGET" >/dev/null 2>&1 || true
fi

run_launcher() {
    local asset="$1" version="$2"
    if [[ "$PLATFORM" == macos ]]; then
        HOME="$WORK/home" \
        BAMDAD_E2E_UPDATE_ASSET="$asset" \
        BAMDAD_E2E_UPDATE_VERSION="$version" \
        BAMDAD_E2E_EXIT_IMMEDIATELY=1 \
            "$LAUNCHER"
    else
        XDG_DATA_HOME="$WORK/data" \
        HOME="$WORK/home" \
        BAMDAD_E2E_UPDATE_ASSET="$asset" \
        BAMDAD_E2E_UPDATE_VERSION="$version" \
        BAMDAD_E2E_EXIT_IMMEDIATELY=1 \
            "$LAUNCHER"
    fi
}

wait_result() {
    local expected="$1"
    for _ in $(seq 1 120); do
        if [[ -f "$RESULT_FILE" ]]; then
            local text
            text="$(cat "$RESULT_FILE")"
            if [[ "$text" == "$expected"* ]]; then
                return 0
            fi
        fi
        sleep 0.25
    done
    echo "result did not become '$expected*'" >&2
    echo "actual: $(cat "$RESULT_FILE" 2>/dev/null || echo '<missing>')" >&2
    echo "log:" >&2
    cat "$LOG_FILE" 2>/dev/null >&2 || true
    return 1
}

echo "--- success: real staged binary updates the release layout ---"
cp "$NEW_BIN" "$STAGE_LAUNCH"
chmod +x "$STAGE_LAUNCH"
printf 'updated-marker\n' >"$STAGE_TREE/updated-marker"
if [[ "$PLATFORM" == linux ]]; then
    printf 'keep\n' >"$TARGET/keep.txt"
fi
if [[ "$PLATFORM" == macos ]]; then
    codesign --force --sign - "$STAGE_LAUNCH" >/dev/null 2>&1 || true
    tar -czf "$WORK/asset.tar.gz" -C "$WORK/stage" Bamdad.app
else
    tar -czf "$WORK/asset.tar.gz" -C "$WORK/stage" .
fi
rm -f "$RESULT_FILE"
run_launcher "$WORK/asset.tar.gz" "$VERSION"
wait_result "ok $VERSION"
"$LAUNCHER" --version | grep -q "$VERSION"
test -f "$TARGET/updated-marker"
if [[ "$PLATFORM" == linux ]]; then
    test -f "$TARGET/keep.txt"
fi
grep -Eq "starting Bamdad|update to .* applied" "$LOG_FILE"
echo "success-update-ok"

echo "--- rollback: staged binary misreports version after installation ---"
cat >"$BAD_LAUNCH" <<BAD
#!/bin/sh
if [ "\${1:-}" = "--version" ]; then
    case "\$0" in
        *extract-*) echo "bamdad $VERSION" ;;
        *) echo "bamdad 0.0.0-bad" ;;
    esac
    exit 0
fi
exit 0
BAD
chmod +x "$BAD_LAUNCH"
printf 'bad-marker\n' >"$BAD_TREE/bad-marker"
if [[ "$PLATFORM" == macos ]]; then
    tar -czf "$WORK/bad.tar.gz" -C "$WORK/bad-stage" Bamdad.app
else
    tar -czf "$WORK/bad.tar.gz" -C "$WORK/bad-stage" .
fi
rm -f "$RESULT_FILE"
run_launcher "$WORK/bad.tar.gz" "$VERSION"
wait_result "failed $VERSION:"
"$LAUNCHER" --version | grep -q "$VERSION"
test ! -e "$TARGET/bad-marker"
test -f "$TARGET/updated-marker"
if [[ "$PLATFORM" == linux ]]; then
    test -f "$TARGET/keep.txt"
fi
echo "rollback-update-ok"

echo "--- refusal: staged binary reports the wrong version before swap ---"
cat >"$CORRUPT_LAUNCH" <<CORRUPT
#!/bin/sh
if [ "\${1:-}" = "--version" ]; then echo "bamdad 9.9.9"; exit 0; fi
exit 0
CORRUPT
chmod +x "$CORRUPT_LAUNCH"
printf 'corrupt-marker\n' >"$CORRUPT_TREE/corrupt-marker"
if [[ "$PLATFORM" == macos ]]; then
    tar -czf "$WORK/corrupt.tar.gz" -C "$WORK/corrupt-stage" Bamdad.app
else
    tar -czf "$WORK/corrupt.tar.gz" -C "$WORK/corrupt-stage" .
fi
rm -f "$RESULT_FILE"
if run_launcher "$WORK/corrupt.tar.gz" "$VERSION"; then
    echo 'corrupted staged binary was accepted' >&2
    exit 1
fi
"$LAUNCHER" --version | grep -q "$VERSION"
test ! -e "$TARGET/corrupt-marker"
test -f "$TARGET/updated-marker"
echo "refusal-update-ok"

echo "self-update-e2e-ok"
