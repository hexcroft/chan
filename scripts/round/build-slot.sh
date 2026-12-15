#!/usr/bin/env bash
# Run one heavy host command (a cargo build or multi-test run, a multi-file
# vitest run, a make target, npm ci) in one of the host-wide build slots at
# the lowest CPU and IO priority.
#
# Waits while every slot is busy, while ops/measuring exists, while the host
# is under memory pressure (10 percent full stall) or IO pressure (40 percent
# full avg60 stall), and while ops/start-paused exists, so lanes building
# beside guests cannot starve the host devserver.
#
# Slots are allocated FIFO through exclusive flocks on ops/slot-tickets/N.
# CARGO_BUILD_JOBS scales dynamically by active slot count (default 4 per
# slot when 2 slots are enabled, 8 when 1 exclusive slot is active, capped
# by nproc; override explicitly with ROUND_BUILD_JOBS).
#
# Usage:
#   ROUND_OPS_DIR=dev/<round>/team/ops scripts/round/build-slot.sh <cmd> [args...]
#   scripts/round/build-slot.sh --ops-dir DIR [--host-repo DIR] [--] <cmd> [args...]
set -u

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
dir=${ROUND_OPS_DIR:-}
host=${ROUND_HOST_REPO:-}

while [ "$#" -gt 0 ]; do
    case $1 in
        --ops-dir)
            dir=${2:-}
            shift 2 || { echo "build-slot: --ops-dir requires a value" >&2; exit 2; }
            ;;
        --ops-dir=*)
            dir=${1#*=}
            shift
            ;;
        --host-repo)
            host=${2:-}
            shift 2 || { echo "build-slot: --host-repo requires a value" >&2; exit 2; }
            ;;
        --host-repo=*)
            host=${1#*=}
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

if [ -z "$dir" ] || [ "$#" -eq 0 ]; then
    echo "usage: ROUND_OPS_DIR=DIR scripts/round/build-slot.sh [--ops-dir DIR] [--host-repo DIR] <command> [args...]" >&2
    exit 2
fi

if [ -z "$host" ]; then
    if common_git=$(git -C "$script_dir" rev-parse --path-format=absolute --git-common-dir 2>/dev/null); then
        host=$(dirname -- "$common_git")
    else
        host=$(cd -- "$script_dir/../.." && pwd -P)
    fi
fi
host=$(realpath -m -- "$host")
dir=$(realpath -m -- "$dir")
mkdir -p "$dir" || exit 1

poll_secs=${ROUND_SLOT_POLL_SECS:-10}
case $poll_secs in ''|*[!0-9]*|0) poll_secs=10 ;; esac

# Tree guard: before taking a ticket, refuse when the working directory is
# the host checkout outside dev/ unless the command explicitly names a tree
# outside that zone. Exit 125.
in_zone() {
    case $1 in
        "$host") return 0 ;;
        "$host"/dev | "$host"/dev/*) return 1 ;;
        "$host"/*) return 0 ;;
        *) return 1 ;;
    esac
}

cwd=$(pwd -P)
if in_zone "$cwd"; then
    named=()
    args=("$@")
    i=0
    while [ "$i" -lt "${#args[@]}" ]; do
        a=${args[$i]}
        nx=${args[$((i + 1))]:-}
        case $a in
            -C | --directory | --prefix)
                [ -n "$nx" ] && named+=("$nx")
                i=$((i + 1))
                ;;
            -C?*)
                named+=("${a#-C}")
                ;;
            --directory=* | --prefix=*)
                named+=("${a#*=}")
                ;;
            --manifest-path)
                [ -n "$nx" ] && named+=("$(dirname -- "$nx")")
                i=$((i + 1))
                ;;
            --manifest-path=*)
                named+=("$(dirname -- "${a#*=}")")
                ;;
            -c)
                if [[ $nx =~ ^[[:space:]]*cd[[:space:]]+([^[:space:]\;\&\|]+)[[:space:]]*\&\& ]]; then
                    d=${BASH_REMATCH[1]}
                    d=${d#[\'\"]}
                    d=${d%[\'\"]}
                    named+=("$d")
                fi
                i=$((i + 1))
                ;;
        esac
        i=$((i + 1))
    done
    verdict=refuse
    for d in "${named[@]}"; do
        r=$(realpath -m -- "$d" 2>/dev/null)
        if [ -z "$r" ] || in_zone "$r"; then
            verdict=refuse
            break
        fi
        verdict=allow
    done
    if [ "$verdict" != allow ]; then
        echo "build-slot: REFUSED (no ticket taken): cwd $cwd is inside $host outside dev/ and command names no tree outside it (named: ${named[*]:-none}). Run from a linked worktree under dev/, or pass make -C DIR, cargo --manifest-path DIR/Cargo.toml, git -C DIR, npm --prefix DIR, or bash -c 'cd DIR && ...'." >&2
        exit 125
    fi
fi

memory_ok() {
    local full
    full=$(awk '/^full/ { split($2, a, "="); print a[2] }' /proc/pressure/memory 2>/dev/null || echo 0)
    [ -n "$full" ] || full=0
    awk -v f="$full" 'BEGIN { exit !(f < 10.0) }'
}

io_ok() {
    local full
    full=$(awk '/^full/ { split($3, a, "="); print a[2] }' /proc/pressure/io 2>/dev/null || echo 0)
    [ -n "$full" ] || full=0
    awk -v f="$full" 'BEGIN { exit !(f <= 40.0) }'
}

paused() {
    [ -e "$dir/start-paused" ]
}

measuring() {
    [ -e "$dir/measuring" ]
}

slot_count() {
    local n
    n=$(cat "$dir/slot-count" 2>/dev/null || true)
    case $n in 2) ;; *) n=1 ;; esac
    echo "$n"
}

compute_build_jobs() {
    local count=$1 cpus jobs
    if [ -n "${ROUND_BUILD_JOBS:-}" ]; then
        case $ROUND_BUILD_JOBS in
            ''|*[!0-9]*|0) ;;
            *) echo "$ROUND_BUILD_JOBS"; return 0 ;;
        esac
    fi
    cpus=$(nproc 2>/dev/null || echo 4)
    case $cpus in ''|*[!0-9]*|0) cpus=4 ;; esac
    if [ "$count" -ge 2 ]; then
        jobs=$((cpus / 2))
        [ "$jobs" -gt 4 ] && jobs=4
    else
        jobs=$cpus
        [ "$jobs" -gt 8 ] && jobs=8
    fi
    [ "$jobs" -lt 1 ] && jobs=1
    echo "$jobs"
}

tickets=$dir/slot-tickets
mkdir -p "$tickets"

take_ticket() {
    exec 8>"$dir/slot-ticket.lock"
    flock 8
    local next
    next=$(cat "$dir/slot-ticket.next" 2>/dev/null || echo 1)
    case $next in ''|*[!0-9]*) next=1 ;; esac
    echo $((next + 1)) > "$dir/slot-ticket.next"
    ticket=$(printf '%09d' "$next")
    exec 7>"$tickets/$ticket"
    flock 7
    echo "$$ $(date -u +%FT%TZ) $*" >&7
    flock -u 8
    exec 8>&-
}

drop_ticket() {
    if [ -n "${ticket:-}" ]; then
        rm -f "$tickets/$ticket"
        ticket=""
        exec 7>&-
    fi
}

first_in_line() {
    local f t
    exec 8>"$dir/slot-ticket.lock"
    flock 8
    for f in "$tickets"/*; do
        [ -e "$f" ] || continue
        t=${f##*/}
        [ "$t" \< "$ticket" ] || continue
        if ( exec 6<"$f" && flock -n 6 ) 2>/dev/null; then
            rm -f "$f"
        elif [ -e "$f" ]; then
            ahead=$((ahead + 1))
        fi
    done
    flock -u 8
    exec 8>&-
    [ "$ahead" -eq 0 ]
}

reading() {
    printf 'memory %s; io %s; start-paused: %s; measuring: %s; slots: %s' \
        "$(awk '/^full/ { print $2 }' /proc/pressure/memory 2>/dev/null || echo n/a)" \
        "$(awk '/^full/ { print $3 }' /proc/pressure/io 2>/dev/null || echo n/a)" \
        "$(head -n 1 "$dir/start-paused" 2>/dev/null || echo no)" \
        "$(head -n 1 "$dir/measuring" 2>/dev/null || echo no)" \
        "$(slot_count)"
}

slot=""
count=1
waited=0
logged=-1
qlogged=-1
slogged=-1
ticket=""
trap drop_ticket EXIT
trap 'drop_ticket; exit 143' TERM
trap 'drop_ticket; exit 130' INT
take_ticket "$@"

while :; do
    ahead=0
    if measuring || ! memory_ok || ! io_ok || paused; then
        if [ "$logged" -lt 0 ] || [ $((waited - logged)) -ge 300 ]; then
            echo "build-slot: waiting on host at $(date -u +%FT%TZ) (${waited}s): $(reading)" >&2
            logged=$waited
        fi
    elif ! first_in_line; then
        if [ "$qlogged" -lt 0 ] || [ $((waited - qlogged)) -ge 300 ]; then
            echo "build-slot: ticket $ticket waiting at $(date -u +%FT%TZ) (${waited}s): $ahead live tickets ahead" >&2
            qlogged=$waited
        fi
    else
        count=$(slot_count)
        for n in $(seq 1 "$count"); do
            exec 9>"$dir/build-slot-$n.lock"
            if flock -n 9; then
                slot=$n
                break 2
            fi
            exec 9>&-
        done
        if [ "$slogged" -lt 0 ] || [ $((waited - slogged)) -ge 300 ]; then
            echo "build-slot: ticket $ticket first in line at $(date -u +%FT%TZ) (${waited}s): all $count slots busy" >&2
            slogged=$waited
        fi
    fi
    sleep "$poll_secs"
    waited=$((waited + poll_secs))
done

drop_ticket
trap - EXIT TERM INT
jobs=$(compute_build_jobs "$count")
[ "$logged" -ge 0 ] && echo "build-slot: host wait over at $(date -u +%FT%TZ) after ${waited}s: $(reading)" >&2
echo "build-slot: slot $slot/$count taken at $(date -u +%FT%TZ) after ${waited}s (CARGO_BUILD_JOBS=$jobs): $*" >&2
export CARGO_BUILD_JOBS="$jobs"
# +39 guarantees reaching niceness +19 even from shells started at negative niceness.
nice -n 39 ionice -c 3 "$@"
rc=$?
echo "build-slot: slot $slot/$count released at $(date -u +%FT%TZ) rc=$rc" >&2
exit "$rc"
