#!/bin/sh
# Run a command with XDG_RUNTIME_DIR set to a fresh, empty, private sentinel
# directory and fail if anything was created or removed in it.
#
# Test processes isolate their sockets in a private directory of their own.
# A test or a spawned child that misses that and falls back to the inherited
# runtime directory binds here instead of in the developer's real one, and
# this check turns that into a failure. Sockets unlink themselves when their
# server stops, so an empty sentinel at the end proves nothing: the
# directory's mtime is set into the past before the run, and any entry
# created or removed during it moves the mtime past a reference file kept
# outside the sentinel.
#
# Exit status: the command's own when it fails, else 1 when the sentinel saw
# an entry (or could not be read), else 0.
#
# Usage: test-socket-sentinel.sh <command> [args...]
set -u

if [ "$#" -eq 0 ]; then
    echo "usage: $0 <command> [args...]" >&2
    exit 2
fi

sentinel=
ref=
# shellcheck disable=SC2329  # runs from the EXIT trap
cleanup() {
    status=$?
    trap - EXIT
    [ -n "$sentinel" ] && rm -rf "$sentinel"
    [ -n "$ref" ] && rm -f "$ref"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# /tmp, not TMPDIR: the sentinel must stay short enough for a socket path
# under it to fit sun_path (104 bytes on macOS), like the servers' own
# fallback directory.
if ! sentinel=$(mktemp -d /tmp/chan-xdg-XXXXXX) || ! ref=$(mktemp /tmp/chan-xdg-ref-XXXXXX); then
    echo "error: test-socket-sentinel: cannot create the sentinel" >&2
    exit 1
fi
# A server validates a runtime directory before binding in it (owner-only,
# mode 0700) and otherwise falls back to the real per-user directory, which
# this check cannot see. Refuse to run unless the sentinel validates.
if ! chmod 0700 "$sentinel" ||
    ! valid=$(find "$sentinel" -maxdepth 0 -perm 0700 -user "$(id -u)" -type d) ||
    [ "$valid" != "$sentinel" ]; then
    echo "error: test-socket-sentinel: $sentinel is not an owner-only 0700 directory" >&2
    exit 1
fi
# Date the sentinel two minutes in the past and the reference one minute in
# the past (both in UTC): old enough to outstrip coarse filesystem mtime
# ticks when an entry is created or removed, yet recent enough that macOS
# tmpclean or Linux tmpfiles never reaps the empty sentinel across midnight.
if ! sentinel_ts=$(TZ=UTC date -d '2 minutes ago' +%Y%m%d%H%M.%S 2>/dev/null ||
    TZ=UTC date -v-2M +%Y%m%d%H%M.%S 2>/dev/null) ||
    ! ref_ts=$(TZ=UTC date -d '1 minute ago' +%Y%m%d%H%M.%S 2>/dev/null ||
        TZ=UTC date -v-1M +%Y%m%d%H%M.%S 2>/dev/null) ||
    ! TZ=UTC touch -t "$sentinel_ts" "$sentinel" ||
    ! TZ=UTC touch -t "$ref_ts" "$ref"; then
    echo "error: test-socket-sentinel: cannot set the sentinel's timestamps" >&2
    exit 1
fi

status=0
XDG_RUNTIME_DIR=$sentinel "$@" || status=$?

seen=0
if ! moved=$(find "$sentinel" -maxdepth 0 -newer "$ref"); then
    echo "error: test-socket-sentinel: cannot read $sentinel after the run" >&2
    seen=1
elif [ -n "$moved" ]; then
    echo "error: test-socket-sentinel: an entry was created or removed in the inherited XDG_RUNTIME_DIR during the run" >&2
    seen=1
fi
if ! left=$(find "$sentinel" -mindepth 1); then
    echo "error: test-socket-sentinel: cannot list $sentinel after the run" >&2
    seen=1
elif [ -n "$left" ]; then
    echo "error: test-socket-sentinel: left in the inherited XDG_RUNTIME_DIR:" >&2
    printf '%s\n' "$left" >&2
    seen=1
fi
if [ "$seen" -ne 0 ]; then
    echo "error: test-socket-sentinel: a test or its child bound or created something in the runtime directory it inherited; give it a private runtime directory of its own" >&2
fi

if [ "$status" -ne 0 ]; then
    exit "$status"
fi
exit "$seen"
