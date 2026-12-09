#!/bin/sh
set -e

if [ -z "$TUG_SPLIT_STDERR" ]; then
    exec 2>&1
fi

log() {
    echo "[tug] $*"
}

DEFAULT_UID=1000
DEFAULT_GID=1000
CONFIG="${TUG_CONFIG:-/data/config.toml}"
STATE_DIR="${TUG_STATE_DIR:-/data/state}"

if [ "$(id -u)" != "0" ]; then
    exec "$@"
fi

if [ -n "$TUG_UID" ]; then
    TARGET_UID="$TUG_UID"
    TARGET_GID="${TUG_GID:-$TUG_UID}"
elif [ -e "$CONFIG" ]; then
    TARGET_UID="$(stat -c %u "$CONFIG")"
    TARGET_GID="$(stat -c %g "$CONFIG")"
elif [ -d /data ] && [ "$(stat -c %u /data)" != "0" ]; then
    TARGET_UID="$(stat -c %u /data)"
    TARGET_GID="$(stat -c %g /data)"
else
    TARGET_UID="$DEFAULT_UID"
    TARGET_GID="$DEFAULT_GID"
fi

if [ "$TARGET_UID" = "0" ]; then
    log "warning: running as root"
    exec tini -- "$@"
fi

mkdir -p /data "$STATE_DIR"
chmod 700 "$STATE_DIR" 2>/dev/null \
    || log "warning: could not chmod 700 $STATE_DIR"
for dir in /data "$STATE_DIR"; do
    if [ "$(stat -c %u "$dir")" != "$TARGET_UID" ]; then
        chown "$TARGET_UID:$TARGET_GID" "$dir" 2>/dev/null \
            || log "warning: could not chown $dir; relying on mount ownership"
    fi
done

if [ "$TARGET_UID" = "$DEFAULT_UID" ] && [ "$TARGET_GID" = "$DEFAULT_GID" ]; then
    RUN_AS="tug"
else
    RUN_AS="$TARGET_UID:$TARGET_GID"
fi

export HOME=/data

log "starting as uid=$TARGET_UID gid=$TARGET_GID home=$HOME config=$CONFIG state=$STATE_DIR"

exec gosu "$RUN_AS" tini -- "$@"
