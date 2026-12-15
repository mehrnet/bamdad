#!/bin/sh
# Replace a Bamdad.app bundle after the old app exits, with rollback and
# optional relaunch. When run from the non-root admin wrapper, RELAUNCH is 0
# and the wrapper starts the app as the logged-in user instead.
#
# Arguments:
#   1 target Bamdad.app path
#   2 staged Bamdad.app path
#   3 launcher path relative to target
#   4 version
#   5 status/result file
#   6 PID of the old app process
#   7 staging directory to remove after success
#   8 relaunch flag (1 = exec launcher, 0 = exit after updating)
set -u

TARGET=$1
STAGE=$2
LAUNCH=$3
VERSION=$4
STATUS=$5
OLD_PID=$6
CLEANUP=$7
RELAUNCH=${8:-1}

log() {
    printf '%s %s\n' "$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null || true)" "$*" >&2
}

write_status() {
    printf '%s\n' "$1" >"$STATUS" 2>/dev/null || true
    chmod 644 "$STATUS" 2>/dev/null || true
}

WAITED=0
while kill -0 "$OLD_PID" 2>/dev/null; do
    if [ "$WAITED" -ge 300 ]; then
        log "timed out waiting for process $OLD_PID to exit"
        write_status "failed $VERSION: old app did not exit"
        exit 1
    fi
    WAITED=$((WAITED + 1))
    sleep 0.2
done

log "applying $VERSION to $TARGET from $STAGE"

if [ ! -d "$TARGET" ] || [ ! -d "$STAGE" ] || [ ! -x "$STAGE/$LAUNCH" ]; then
    log "update inputs are incomplete"
    write_status "failed $VERSION: update files are incomplete"
    exit 1
fi

PARENT=$(dirname "$TARGET")
NEW="$PARENT/.bamdad-new-$$"
BACKUP="$PARENT/.bamdad-old-$$"
rm -rf "$NEW" "$BACKUP"

copy_app() {
    if command -v ditto >/dev/null 2>&1; then
        ditto "$STAGE" "$NEW"
    else
        cp -a "$STAGE" "$NEW"
    fi
}

if ! copy_app; then
    log "could not copy the new app bundle"
    rm -rf "$NEW" 2>/dev/null || true
    rm -rf "$CLEANUP" 2>/dev/null || true
    write_status "failed $VERSION: could not copy new app bundle"
    if [ "$RELAUNCH" = 1 ] && [ -x "$TARGET/$LAUNCH" ]; then
        exec "$TARGET/$LAUNCH" </dev/null >/dev/null 2>&1
    fi
    exit 1
fi

SWAPPED=0
if mv "$TARGET" "$BACKUP" && mv "$NEW" "$TARGET"; then
    SWAPPED=1
fi

FAILED=""
if [ "$SWAPPED" = 1 ]; then
    NEW_VERSION=$("$TARGET/$LAUNCH" --version 2>/dev/null || true)
    case "$NEW_VERSION" in
        *"$VERSION"*) ;;
        *) FAILED="installed app reported '$NEW_VERSION'" ;;
    esac
else
    FAILED="could not swap app bundle"
    rm -rf "$NEW" 2>/dev/null || true
    [ -e "$TARGET" ] || mv "$BACKUP" "$TARGET" 2>/dev/null || true
fi

if [ -z "$FAILED" ]; then
    rm -rf "$BACKUP" "$CLEANUP" 2>/dev/null || true
    write_status "ok $VERSION"
    log "update to $VERSION applied"
    if [ "$RELAUNCH" = 1 ]; then
        exec "$TARGET/$LAUNCH" </dev/null >/dev/null 2>&1
    fi
    exit 0
fi

log "update failed ($FAILED); restoring previous app"
if [ "$SWAPPED" = 1 ]; then
    rm -rf "$TARGET" 2>/dev/null || true
    mv "$BACKUP" "$TARGET" 2>/dev/null || true
fi
rm -rf "$CLEANUP" "$NEW" 2>/dev/null || true
write_status "failed $VERSION: $FAILED"
if [ "$RELAUNCH" = 1 ] && [ -x "$TARGET/$LAUNCH" ]; then
    exec "$TARGET/$LAUNCH" </dev/null >/dev/null 2>&1
fi
exit 1
