#!/usr/bin/env bash
# Launch a long-running round operation (gate, heavy bench, print-mode review)
# inside a detached systemd-run --user unit so seat recycles (`cs terminal
# restart`) never kill it.
#
# Writes ART_DIR/{unit,cmd,start,end,rc,out.log}; `rc` is written atomically
# only after the command finishes, preserving the command's exact exit code.
#
# Usage:
#   scripts/round/run-unit.sh [--wait] [--nice N] [--workdir DIR] \
#       [--env KEY=VAL]... [--no-systemd] <unit-name> <artifact-dir> -- <cmd> [args...]
set -u

wait_mode=0
nice_val=10
workdir=""
no_systemd=0
extra_env=()

while [ "$#" -gt 0 ]; do
    case $1 in
        --wait)
            wait_mode=1
            shift
            ;;
        --nice)
            nice_val=${2:-}
            shift 2 || { echo "run-unit: --nice requires a value" >&2; exit 2; }
            ;;
        --nice=*)
            nice_val=${1#*=}
            shift
            ;;
        --workdir)
            workdir=${2:-}
            shift 2 || { echo "run-unit: --workdir requires a value" >&2; exit 2; }
            ;;
        --workdir=*)
            workdir=${1#*=}
            shift
            ;;
        --env)
            extra_env+=("${2:-}")
            shift 2 || { echo "run-unit: --env requires KEY=VAL" >&2; exit 2; }
            ;;
        --env=*)
            extra_env+=("${1#*=}")
            shift
            ;;
        --no-systemd)
            no_systemd=1
            shift
            ;;
        --)
            shift
            break
            ;;
        -*)
            echo "run-unit: unknown option: $1" >&2
            exit 2
            ;;
        *)
            break
            ;;
    esac
done

unit_name=${1:-}
art_dir=${2:-}
if [ -z "$unit_name" ] || [ -z "$art_dir" ]; then
    echo "usage: scripts/round/run-unit.sh [--wait] [--nice N] [--workdir DIR] [--no-systemd] <unit-name> <artifact-dir> -- <command> [args...]" >&2
    exit 2
fi
shift 2

if [ "${1:-}" = "--" ]; then
    shift
fi
if [ "$#" -eq 0 ]; then
    echo "run-unit: missing command after artifact-dir" >&2
    exit 2
fi

case $unit_name in
    *[!A-Za-z0-9_.@-]*)
        echo "run-unit: invalid unit name '$unit_name'" >&2
        exit 2
        ;;
esac
case $nice_val in
    ''|*[!0-9-]*)
        echo "run-unit: --nice must be an integer" >&2
        exit 2
        ;;
esac

if [ -z "$workdir" ]; then
    workdir=$(pwd -P)
else
    workdir=$(realpath -m -- "$workdir")
fi
art_dir=$(realpath -m -- "$art_dir")
mkdir -p "$art_dir" || exit 1
rm -f "$art_dir/rc" "$art_dir/rc.tmp" "$art_dir/end"

printf '%s\n' "$unit_name" > "$art_dir/unit"
printf '%q ' "$@" > "$art_dir/cmd"
printf '\n' >> "$art_dir/cmd"

# Runner script passed to bash -c so redirection and exit-code capture happen
# inside the unit without piping stdout/stderr through anything that masks rc.
runner='
set -u
art=$1
wd=$2
shift 2
cd "$wd" || { echo 97 > "$art/rc.tmp" && mv -f "$art/rc.tmp" "$art/rc"; exit 97; }
date -u +%FT%TZ > "$art/start"
"$@" > "$art/out.log" 2>&1
rc=$?
printf "%s\n" "$rc" > "$art/rc.tmp" && mv -f "$art/rc.tmp" "$art/rc"
date -u +%FT%TZ > "$art/end"
exit "$rc"
'

# Forward only safe non-secret build/round variables to systemd-run (systemd
# user units do not inherit the caller shell's environment).
forwarded_env=()
for _k in PATH TMPDIR CARGO_HOME CARGO_TARGET_DIR CARGO_BUILD_JOBS RUSTFLAGS RUSTDOCFLAGS XDG_CACHE_HOME; do
    if [ -n "${!_k+x}" ]; then
        forwarded_env+=("${_k}=${!_k}")
    fi
done
for _prefix in ROUND_ GUEST_GATE_; do
    while IFS= read -r _k; do
        [ -n "$_k" ] || continue
        forwarded_env+=("${_k}=${!_k}")
    done < <(compgen -v "$_prefix" || true)
done
for _kv in "${extra_env[@]}"; do
    case $_kv in
        *=*) forwarded_env+=("$_kv") ;;
        *) echo "run-unit: --env value '$_kv' must be KEY=VAL" >&2; exit 2 ;;
    esac
done

if [ "$no_systemd" -eq 1 ]; then
    if [ "$wait_mode" -eq 1 ]; then
        env "${forwarded_env[@]}" bash -c "$runner" _ "$art_dir" "$workdir" "$@"
        exit $?
    fi
    nohup env "${forwarded_env[@]}" bash -c "$runner" _ "$art_dir" "$workdir" "$@" >/dev/null 2>&1 &
    pid=$!
    printf '%s\n' "$pid" > "$art_dir/pid"
    echo "run-unit: started direct pid=$pid unit=$unit_name art=$art_dir"
    exit 0
fi

sd_args=(--user --collect "--nice=$nice_val" "--unit=$unit_name" "--working-directory=$workdir")
for _kv in "${forwarded_env[@]}"; do
    sd_args+=("--setenv=$_kv")
done
if [ "$wait_mode" -eq 1 ]; then
    sd_args+=(--wait --quiet)
fi

systemd-run "${sd_args[@]}" -- bash -c "$runner" _ "$art_dir" "$workdir" "$@"
rc=$?
if [ "$wait_mode" -eq 1 ]; then
    if [ -f "$art_dir/rc" ]; then
        exit "$(cat "$art_dir/rc")"
    fi
    exit "$rc"
fi
if [ "$rc" -ne 0 ]; then
    echo "run-unit: failed to start unit $unit_name (rc=$rc)" >&2
    exit "$rc"
fi
echo "run-unit: started unit=$unit_name art=$art_dir"
exit 0
