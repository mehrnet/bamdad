#!/bin/sh
# Apply a downloaded Bamdad tar.gz update in place, preserving unrelated files
# if the user extracted the portable archive into a shared directory.
#
# Arguments:
#   1 target install directory
#   2 staged update directory
#   3 launcher path relative to target
#   4 version
#   5 status/result file
#   6 PID of the old app process
#   7 staging directory to remove after success
set -u

TARGET=$1
STAGE=$2
LAUNCH=$3
VERSION=$4
STATUS=$5
OLD_PID=$6
CLEANUP=$7

log() {
    printf '%s %s\n' "$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null || true)" "$*" >&2
}

write_status() {
    printf '%s\n' "$1" >"$STATUS" 2>/dev/null || true
    chmod 644 "$STATUS" 2>/dev/null || true
}

sync_filesystem() {
    sync 2>/dev/null || true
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

WORK=$(mktemp -d "${TMPDIR:-/tmp}/bamdad-update.XXXXXX") || {
    log "could not create update work directory"
    write_status "failed $VERSION: could not create work directory"
    exit 1
}
BACKUP="$WORK/backup"
FILES="$WORK/files"
BACKED_UP="$WORK/backed-up"
CREATED="$WORK/created"
mkdir -p "$BACKUP"
: >"$FILES"
: >"$BACKED_UP"
: >"$CREATED"

(cd "$STAGE" && find . -type f -print) | sed 's#^\./##' | sort >"$FILES" || {
    log "could not enumerate staged files"
    rm -rf "$WORK"
    write_status "failed $VERSION: could not enumerate staged files"
    exit 1
}
if ! grep -Fxq "$LAUNCH" "$FILES"; then
    log "staged launcher $LAUNCH is missing"
    rm -rf "$WORK"
    write_status "failed $VERSION: staged launcher is missing"
    exit 1
fi

restore_backups() {
    if [ -s "$BACKED_UP" ]; then
        while IFS= read -r rel; do
            [ -n "$rel" ] || continue
            dir=$(dirname "$rel")
            mkdir -p "$TARGET/$dir" 2>/dev/null || true
            cp -p "$BACKUP/$rel" "$TARGET/$rel" 2>/dev/null || true
        done <"$BACKED_UP"
    fi
    if [ -s "$CREATED" ]; then
        while IFS= read -r rel; do
            [ -n "$rel" ] || continue
            rm -f "$TARGET/$rel" 2>/dev/null || true
        done <"$CREATED"
    fi
}

FAILED=""
while IFS= read -r rel; do
    [ -n "$rel" ] || continue
    src="$STAGE/$rel"
    dst="$TARGET/$rel"
    dir=$(dirname "$rel")
    if ! mkdir -p "$TARGET/$dir"; then
        FAILED="could not create directory $dir"
        break
    fi
    if [ -e "$dst" ]; then
        if ! mkdir -p "$BACKUP/$dir" || ! cp -p "$dst" "$BACKUP/$rel"; then
            FAILED="could not back up $rel"
            break
        fi
        printf '%s\n' "$rel" >>"$BACKED_UP"
    else
        printf '%s\n' "$rel" >>"$CREATED"
    fi
    tmp="$TARGET/$dir/.bamdad-update-$$"
    if ! cp -p "$src" "$tmp" || ! mv -f "$tmp" "$dst"; then
        rm -f "$tmp" 2>/dev/null || true
        FAILED="could not replace $rel"
        break
    fi
done <"$FILES"

if [ -z "$FAILED" ]; then
    # Verify the installed binary reports the requested version before
    # retiring the backup or old files.
    NEW_VERSION=$("$TARGET/$LAUNCH" --version 2>/dev/null || true)
    case "$NEW_VERSION" in
        *"$VERSION"*) ;;
        *)
            FAILED="installed binary reported '$NEW_VERSION'"
            ;;
    esac
fi

if [ -z "$FAILED" ]; then
    sync_filesystem
    rm -rf "$BACKUP" "$CLEANUP" 2>/dev/null || true
    rm -rf "$WORK" 2>/dev/null || true
    write_status "ok $VERSION"
    log "update to $VERSION applied; starting Bamdad"
    cd "$TARGET" 2>/dev/null || true
    exec "$TARGET/$LAUNCH" </dev/null >/dev/null 2>&1
fi

log "update failed ($FAILED); restoring previous files"
restore_backups
sync_filesystem
rm -rf "$CLEANUP" "$WORK" 2>/dev/null || true
write_status "failed $VERSION: $FAILED"
if [ -x "$TARGET/$LAUNCH" ]; then
    cd "$TARGET" 2>/dev/null || true
    exec "$TARGET/$LAUNCH" </dev/null >/dev/null 2>&1
fi
exit 1
