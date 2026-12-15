#!/bin/sh
# Wait for Bamdad to quit, ask for administrator authorization, run the bundle
# replacement as root, then relaunch Bamdad as the original user.
set -u

OLD_PID=$1
TARGET=$2
LAUNCH=$3
APPLY_SCRIPT=$4
STAGE=$5
VERSION=$6
STATUS=$7
CLEANUP=$8

WAITED=0
while kill -0 "$OLD_PID" 2>/dev/null; do
    if [ "$WAITED" -ge 300 ]; then
        printf 'failed %s: old app did not exit\n' "$VERSION" >"$STATUS" 2>/dev/null || true
        exit 1
    fi
    WAITED=$((WAITED + 1))
    sleep 0.2
done

/usr/bin/osascript - "$APPLY_SCRIPT" "$TARGET" "$STAGE" "$LAUNCH" "$VERSION" "$STATUS" "$OLD_PID" "$CLEANUP" "0" <<'APPLESCRIPT'
on run argv
    set commandText to "/bin/sh"
    repeat with itemValue in argv
        set commandText to commandText & " " & quoted form of itemValue
    end repeat
    do shell script commandText with administrator privileges
end run
APPLESCRIPT

if [ ! -s "$STATUS" ]; then
    printf 'failed %s: update cancelled or administrator authorization was not granted\n' "$VERSION" >"$STATUS" 2>/dev/null || true
    chmod 644 "$STATUS" 2>/dev/null || true
fi

if [ -x "$TARGET/$LAUNCH" ]; then
    exec "$TARGET/$LAUNCH" </dev/null >/dev/null 2>&1
fi
exit 1
