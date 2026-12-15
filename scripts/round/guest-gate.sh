#!/usr/bin/env bash
# Wait until the shared host allows a heavy guest, emulator, VM, or browser
# job to start: memory full avg60 under 10, foreground runnable threads below
# threshold across the quiet window, available memory above floor (higher
# while ops/vm-running exists), optional devserver service active, and neither
# ops/start-paused nor ops/measuring present.
#
# Exits 0 when open, 3 when BOUND seconds elapse first.
#
# Usage:
#   ROUND_OPS_DIR=dev/<round>/team/ops scripts/round/guest-gate.sh LABEL BOUND
#   scripts/round/guest-gate.sh --ops-dir DIR LABEL BOUND
set -u

ops=${ROUND_OPS_DIR:-}
while [ "$#" -gt 0 ]; do
    case $1 in
        --ops-dir)
            ops=${2:-}
            shift 2 || { echo "guest-gate: --ops-dir requires a value" >&2; exit 2; }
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

LABEL=${1:-}
BOUND=${2:-}
if [ -z "$ops" ] || [ -z "$LABEL" ] || [ -z "$BOUND" ]; then
    echo "usage: ROUND_OPS_DIR=DIR scripts/round/guest-gate.sh [--ops-dir DIR] LABEL BOUND" >&2
    exit 2
fi

QUIET=${GUEST_GATE_QUIET_SECS:-60}
POLL=${GUEST_GATE_POLL_SECS:-30}
DEVSERVER_SVC=${ROUND_DEVSERVER_SERVICE:-chan-devserver.service}
MIN_AVAIL_GB=${GUEST_GATE_MIN_AVAIL_GB:-8}
VM_MIN_AVAIL_GB=${GUEST_GATE_VM_MIN_AVAIL_GB:-12}
MAX_FGLOAD=${GUEST_GATE_MAX_FGLOAD:-12}

case $POLL in ''|*[!0-9]*|0) POLL=30 ;; esac
case $QUIET in ''|*[!0-9]*) QUIET=60 ;; esac
case $BOUND in ''|*[!0-9]*) echo "guest-gate: BOUND must be an integer" >&2; exit 2 ;; esac

ops=$(realpath -m -- "$ops")
WF=$ops/gate-waiting/$LABEL

now() { date -u +%FT%TZ; }
fgload() { ps -eLo stat=,ni=,cls= | awk '$1 ~ /^R/ && $3 != "IDL" && ($2 == "-" || $2 < 10) { n++ } END { print n + 0 }'; }
memfull() { awk '/^full/ { for (i = 1; i <= NF; i++) if ($i ~ /^avg60=/) { sub("avg60=", "", $i); print int($i) } }' /proc/pressure/memory 2>/dev/null || echo 0; }
avail_gb() { free -g | awk '/^Mem:/ { print $7 + 0 }'; }

closed() {
    local mf fg av
    if [ -e "$ops/start-paused" ]; then
        echo "paused: $(head -n 1 "$ops/start-paused")"
        return 0
    fi
    if [ -e "$ops/measuring" ]; then
        echo "measuring: $(head -n 1 "$ops/measuring")"
        return 0
    fi
    mf=$(memfull)
    [ -n "$mf" ] || mf=0
    if [ "$mf" -ge 10 ]; then
        echo "memory full avg60 $mf"
        return 0
    fi
    if [ "$DEVSERVER_SVC" != "none" ] && [ -n "$DEVSERVER_SVC" ]; then
        if ! systemctl --user is-active --quiet "$DEVSERVER_SVC"; then
            echo "$DEVSERVER_SVC not active"
            return 0
        fi
    fi
    fg=$(fgload)
    if [ "$fg" -ge "$MAX_FGLOAD" ]; then
        echo "foreground runnable $fg, load $(cut -d' ' -f1 /proc/loadavg)"
        return 0
    fi
    av=$(avail_gb)
    if [ "$av" -lt "$MIN_AVAIL_GB" ]; then
        echo "available ${av}G under ${MIN_AVAIL_GB}G"
        return 0
    fi
    if [ -e "$ops/vm-running" ] && [ "$av" -lt "$VM_MIN_AVAIL_GB" ]; then
        echo "VM running and available ${av}G under ${VM_MIN_AVAIL_GB}G"
        return 0
    fi
    return 1
}

mkdir -p "$ops/gate-waiting"
now > "$WF"
trap 'rm -f -- "${WF:?}"' EXIT

w=0
quiet=0
last=""
while :; do
    if r=$(closed); then
        quiet=0
        last=$r
    else
        quiet=$((quiet + POLL))
    fi
    if [ "$quiet" -ge "$QUIET" ] && ! closed >/dev/null; then
        echo "gate $LABEL: open after ${w}s $(now) load $(cut -d' ' -f1-3 /proc/loadavg) foreground-runnable $(fgload) memory-full-avg60 $(memfull)"
        exit 0
    fi
    if [ "$w" -ge "$BOUND" ]; then
        echo "gate $LABEL: still closed after ${w}s ($last) $(now)" >&2
        exit 3
    fi
    sleep "$POLL"
    w=$((w + POLL))
done
