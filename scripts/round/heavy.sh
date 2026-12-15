#!/usr/bin/env bash
# Run one heavy job (a browser suite, a containerized build, a Postgres guest,
# an Android emulator run, or a Windows VM run) while holding the round's
# exclusive heavy-work lock.
#
# Refuses non-unit invocations (exit 4) unless systemd's INVOCATION_ID is set
# or ROUND_ALLOW_DIRECT=1 is passed explicitly, so an interactive shell can
# never strand heavy.lock. Use scripts/round/run-unit.sh to launch heavy jobs.
#
# Usage:
#   ROUND_OPS_DIR=dev/<round>/team/ops scripts/round/heavy.sh JOB-ID <cmd> [args...]
#   scripts/round/heavy.sh --ops-dir DIR JOB-ID <cmd> [args...]
set -u

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
ops=${ROUND_OPS_DIR:-}

while [ "$#" -gt 0 ]; do
    case $1 in
        --ops-dir)
            ops=${2:-}
            shift 2 || { echo "heavy: --ops-dir requires a value" >&2; exit 2; }
            ;;
        --ops-dir=*)
            ops=${1#*=}
            shift
            ;;
        --)
            shift
            break
            ;;
        *)
            break
            ;;
    esac
done

JOB=${1:-}
if [ -z "$ops" ] || [ -z "$JOB" ] || [ "$#" -lt 2 ]; then
    echo "usage: ROUND_OPS_DIR=DIR scripts/round/heavy.sh [--ops-dir DIR] JOB-ID <command> [args...]" >&2
    exit 2
fi
shift

if [ -z "${INVOCATION_ID:-}" ] && [ "${ROUND_ALLOW_DIRECT:-0}" != "1" ]; then
    echo "heavy $JOB: REFUSED (exit 4): heavy.lock must be held by a systemd-run unit (INVOCATION_ID unset). Launch through scripts/round/run-unit.sh, or set ROUND_ALLOW_DIRECT=1 for dry testing." >&2
    exit 4
fi

ops=$(realpath -m -- "$ops")
mkdir -p "$ops" || exit 1

if [ -n "${ROUND_HEAVY_LOCK:-}" ]; then
    LOCK=$ROUND_HEAVY_LOCK
elif [ -f "$ops/lock-path" ]; then
    LOCK=$(cat "$ops/lock-path")
else
    LOCK=$ops/heavy.lock
fi

GATE_BOUND=${ROUND_GATE_BOUND_SECS:-14400}

now() { date -u +%FT%TZ; }
memfull() { awk '/^full/ { for (i = 1; i <= NF; i++) if ($i ~ /^avg60=/) { sub("avg60=", "", $i); print int($i) } }' /proc/pressure/memory 2>/dev/null || echo 0; }

exec 9>"$LOCK"
echo "heavy $JOB: waiting for the lock $LOCK $(now)"
flock 9

also=${ROUND_ALSO_LOCK:-}
if [ -z "$also" ] && [ -f "$ops/also-lock" ]; then
    also=$(cat "$ops/also-lock")
fi
if [ -n "$also" ] && [ "$also" -ef "$LOCK" ]; then
    echo "heavy $JOB: REFUSED also-lock names our own lock $(now)" >&2
    exit 3
fi
if [ -n "$also" ]; then
    if ! exec 8<"$also"; then
        echo "heavy $JOB: REFUSED cannot open also-lock $also $(now)" >&2
        exit 3
    fi
    echo "heavy $JOB: waiting for the other round's lock $also $(now)"
    flock 8
fi

echo "heavy $JOB: waiting on the guest gate $(now)"
if ! ROUND_OPS_DIR="$ops" bash "$script_dir/guest-gate.sh" "heavy-$JOB" "$GATE_BOUND"; then
    echo "heavy $JOB: guest gate still closed after ${GATE_BOUND}s; not started $(now)" >&2
    exit 3
fi

echo "$JOB started $(now)" > "$ops/heavy-running"
trap 'rm -f -- "$ops/heavy-running"; echo "heavy $JOB: lock released $(now)"' EXIT
echo "heavy $JOB: lock held $(now) load=$(cut -d' ' -f1-3 /proc/loadavg) $(free -g | awk '/^Mem:/ {print "mem_used=" $3 "G avail=" $7 "G"}') memory-full-avg60=$(memfull)"

# Agent shells may start at negative niceness, which sudo and sdme preserve.
# Raise niceness to at least 10 so heavy jobs sit below the host devserver.
cur_nice=$(nice)
inc=$((10 - cur_nice))
if [ "$inc" -gt 0 ]; then
    nice -n "$inc" "$@"
else
    "$@"
fi
rc=$?
echo "heavy $JOB: rc=$rc $(now)"
exit "$rc"
