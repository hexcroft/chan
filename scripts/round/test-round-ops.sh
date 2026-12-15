#!/usr/bin/env bash
# Self-contained behavioural and adversarial checks for scripts/round/*.sh.
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
REPO_ROOT=$(cd -- "$SCRIPT_DIR/../.." && pwd -P)

SCRATCH=$(mktemp -d /tmp/chan-round-ops-test.XXXXXX)
trap 'rm -rf -- "$SCRATCH"' EXIT

pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1" >&2; exit 1; }

# 1. env.sh: clears color/agent vars, orders tauri-cli ahead of cargo bin, sets short 0700 TMPDIR.
(
    export CLICOLOR_FORCE=1 FORCE_COLOR=3 CLICOLOR=1
    export CLAUDECODE=1 CLAUDE_CODE=1 AI_AGENT=1
    export CARGO_HOME="$SCRATCH/cargo"
    wt="$SCRATCH/wt"
    lane="t$$"
    trap 'rm -rf -- "/tmp/chan-r-$lane"' EXIT
    # shellcheck source=scripts/round/env.sh
    source "$SCRIPT_DIR/env.sh" "$wt" "$lane"
    [ -z "${CLICOLOR_FORCE+x}" ] || fail "CLICOLOR_FORCE still set"
    [ -z "${FORCE_COLOR+x}" ] || fail "FORCE_COLOR still set"
    [ -z "${CLICOLOR+x}" ] || fail "CLICOLOR still set"
    [ -z "${CLAUDECODE+x}" ] || fail "CLAUDECODE still set"
    [ -z "${CLAUDE_CODE+x}" ] || fail "CLAUDE_CODE still set"
    [ -z "${AI_AGENT+x}" ] || fail "AI_AGENT still set"
    case "$PATH" in
        "$wt/.build-tools/tauri-cli/bin:$CARGO_HOME/bin:"*) ;;
        *) fail "unexpected PATH prefix: $PATH" ;;
    esac
    [ "$TMPDIR" = "/tmp/chan-r-$lane" ] || fail "unexpected TMPDIR: $TMPDIR"
    mode=$(stat -c '%a' "$TMPDIR")
    [ "$mode" = "700" ] || fail "TMPDIR mode is $mode, want 700"
)
pass "env.sh normalizes color/agent vars, PATH order, and 0700 short TMPDIR"

# Red control for env.sh: rejects path-traversal LANE_ID.
rc=0
bash -c 'source "$1" "" "../bad"' _ "$SCRIPT_DIR/env.sh" 2>/dev/null || rc=$?
[ "$rc" -eq 2 ] || fail "env.sh accepted bad LANE_ID (rc=$rc, want 2)"
pass "env.sh refuses invalid LANE_ID"

# 2. build-slot.sh: tree guard refuses host checkout outside dev/ (exit 125).
OPS="$SCRATCH/ops"
mkdir -p "$OPS"
FAKE_HOST="$SCRATCH/fake-host"
mkdir -p "$FAKE_HOST/crates" "$FAKE_HOST/dev/wt/lane1"

rc=0
(cd "$FAKE_HOST/crates" && ROUND_OPS_DIR="$OPS" ROUND_HOST_REPO="$FAKE_HOST" \
    bash "$SCRIPT_DIR/build-slot.sh" true) 2>/dev/null || rc=$?
[ "$rc" -eq 125 ] || fail "build-slot tree guard returned $rc, want 125"
pass "build-slot.sh refuses host checkout outside dev/ (exit 125)"

# build-slot.sh allows worktree under dev/, sets dynamic CARGO_BUILD_JOBS, preserves nonzero rc.
echo 1 > "$OPS/slot-count"
jobs1=$(cd "$FAKE_HOST/dev/wt/lane1" && ROUND_OPS_DIR="$OPS" ROUND_HOST_REPO="$FAKE_HOST" \
    ROUND_SLOT_POLL_SECS=1 bash "$SCRIPT_DIR/build-slot.sh" bash -c 'echo "$CARGO_BUILD_JOBS"' 2>/dev/null)
echo 2 > "$OPS/slot-count"
jobs2=$(cd "$FAKE_HOST/dev/wt/lane1" && ROUND_OPS_DIR="$OPS" ROUND_HOST_REPO="$FAKE_HOST" \
    ROUND_SLOT_POLL_SECS=1 bash "$SCRIPT_DIR/build-slot.sh" bash -c 'echo "$CARGO_BUILD_JOBS"' 2>/dev/null)
jobs_override=$(cd "$FAKE_HOST/dev/wt/lane1" && ROUND_OPS_DIR="$OPS" ROUND_HOST_REPO="$FAKE_HOST" \
    ROUND_BUILD_JOBS=3 ROUND_SLOT_POLL_SECS=1 bash "$SCRIPT_DIR/build-slot.sh" bash -c 'echo "$CARGO_BUILD_JOBS"' 2>/dev/null)

[ "$jobs1" -ge 1 ] && [ "$jobs1" -le 8 ] || fail "unexpected exclusive jobs1=$jobs1"
[ "$jobs2" -ge 1 ] && [ "$jobs2" -le 4 ] || fail "unexpected shared jobs2=$jobs2"
[ "$jobs_override" -eq 3 ] || fail "ROUND_BUILD_JOBS override got $jobs_override, want 3"

rc=0
(cd "$FAKE_HOST/dev/wt/lane1" && ROUND_OPS_DIR="$OPS" ROUND_HOST_REPO="$FAKE_HOST" \
    ROUND_SLOT_POLL_SECS=1 bash "$SCRIPT_DIR/build-slot.sh" bash -c 'exit 19') 2>/dev/null || rc=$?
[ "$rc" -eq 19 ] || fail "build-slot masked nonzero exit code: got $rc, want 19"
pass "build-slot.sh dynamic CARGO_BUILD_JOBS (exclusive=$jobs1 shared=$jobs2) and rc preservation"

# build-slot.sh FIFO exclusion when slot-count=1.
echo 1 > "$OPS/slot-count"
order_log="$SCRATCH/slot-order.log"
(cd "$FAKE_HOST/dev/wt/lane1" && ROUND_OPS_DIR="$OPS" ROUND_HOST_REPO="$FAKE_HOST" \
    ROUND_SLOT_POLL_SECS=1 bash "$SCRIPT_DIR/build-slot.sh" bash -c 'echo A-start >> "$1"; sleep 1; echo A-end >> "$1"' _ "$order_log") 2>/dev/null &
pid_a=$!
sleep 0.2
(cd "$FAKE_HOST/dev/wt/lane1" && ROUND_OPS_DIR="$OPS" ROUND_HOST_REPO="$FAKE_HOST" \
    ROUND_SLOT_POLL_SECS=1 bash "$SCRIPT_DIR/build-slot.sh" bash -c 'echo B-start >> "$1"; echo B-end >> "$1"' _ "$order_log") 2>/dev/null &
pid_b=$!
wait "$pid_a"
wait "$pid_b"
want_order=$(printf 'A-start\nA-end\nB-start\nB-end\n')
got_order=$(cat "$order_log")
[ "$got_order" = "$want_order" ] || fail "build-slot overlap detected: $got_order"
pass "build-slot.sh enforces exclusive FIFO slot locking"

# 3. guest-gate.sh: opens when clear and fails closed (rc=3) while ops/measuring exists.
touch "$OPS/measuring"
rc=0
ROUND_OPS_DIR="$OPS" ROUND_DEVSERVER_SERVICE=none GUEST_GATE_QUIET_SECS=0 GUEST_GATE_POLL_SECS=1 \
    bash "$SCRIPT_DIR/guest-gate.sh" test-closed 1 >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 3 ] || fail "guest-gate should fail closed with 3 while measuring, got $rc"
rm -f "$OPS/measuring"
[ ! -e "$OPS/gate-waiting/test-closed" ] || fail "guest-gate left stale gate-waiting entry"

ROUND_OPS_DIR="$OPS" ROUND_DEVSERVER_SERVICE=none GUEST_GATE_QUIET_SECS=0 GUEST_GATE_POLL_SECS=1 \
    GUEST_GATE_MIN_AVAIL_GB=0 GUEST_GATE_MAX_FGLOAD=9999 \
    bash "$SCRIPT_DIR/guest-gate.sh" test-open 5 >/dev/null
[ ! -e "$OPS/gate-waiting/test-open" ] || fail "guest-gate left stale gate-waiting entry after open"
pass "guest-gate.sh fails closed while measuring, opens cleanly, and removes waiting marker"

# 4. heavy.sh: refuses non-unit execution (exit 4) and self-referential also-lock (exit 3).
rc=0
env -u INVOCATION_ID ROUND_OPS_DIR="$OPS" bash "$SCRIPT_DIR/heavy.sh" j-nounit true >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 4 ] || fail "heavy.sh allowed non-unit invocation (rc=$rc, want 4)"

echo "$OPS/heavy.lock" > "$OPS/lock-path"
echo "$OPS/heavy.lock" > "$OPS/also-lock"
rc=0
INVOCATION_ID=test-unit ROUND_OPS_DIR="$OPS" bash "$SCRIPT_DIR/heavy.sh" j-selflock true >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 3 ] || fail "heavy.sh accepted self-referential also-lock (rc=$rc, want 3)"
rm -f "$OPS/also-lock"

# heavy.sh succeeds under INVOCATION_ID, records and cleans up heavy-running, preserves nonzero rc.
marker_seen="$SCRATCH/heavy-marker.txt"
INVOCATION_ID=test-unit ROUND_OPS_DIR="$OPS" ROUND_DEVSERVER_SERVICE=none \
    GUEST_GATE_QUIET_SECS=0 GUEST_GATE_POLL_SECS=1 GUEST_GATE_MIN_AVAIL_GB=0 GUEST_GATE_MAX_FGLOAD=9999 \
    bash "$SCRIPT_DIR/heavy.sh" j-ok bash -c 'cat "$1/heavy-running" > "$2"' _ "$OPS" "$marker_seen" >/dev/null
grep -q '^j-ok started ' "$marker_seen" || fail "heavy-running marker missing during job"
[ ! -e "$OPS/heavy-running" ] || fail "heavy-running marker leaked after exit"

rc=0
INVOCATION_ID=test-unit ROUND_OPS_DIR="$OPS" ROUND_DEVSERVER_SERVICE=none \
    GUEST_GATE_QUIET_SECS=0 GUEST_GATE_POLL_SECS=1 GUEST_GATE_MIN_AVAIL_GB=0 GUEST_GATE_MAX_FGLOAD=9999 \
    bash "$SCRIPT_DIR/heavy.sh" j-fail bash -c 'exit 23' >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 23 ] || fail "heavy.sh masked exit code: got $rc, want 23"
pass "heavy.sh enforces unit guard, rejects self also-lock, cleans heavy-running, preserves rc"

# 5. run-unit.sh: verifies artifact contract (--no-systemd --wait) for rc=0 and rc=17.
art_ok="$SCRATCH/art-ok"
bash "$SCRIPT_DIR/run-unit.sh" --no-systemd --wait --workdir "$REPO_ROOT" --env EXTRA_VAL=42 test-ok "$art_ok" -- bash -c 'echo "hello-unit:$EXTRA_VAL"'
[ "$(cat "$art_ok/rc")" = "0" ] || fail "run-unit rc file != 0"
[ "$(cat "$art_ok/unit")" = "test-ok" ] || fail "run-unit unit file mismatch"
[ -s "$art_ok/start" ] && [ -s "$art_ok/end" ] && [ -s "$art_ok/cmd" ] || fail "run-unit missing stamps"
grep -qx 'hello-unit:42' "$art_ok/out.log" || fail "run-unit out.log missing output"

art_fail="$SCRATCH/art-fail"
rc=0
bash "$SCRIPT_DIR/run-unit.sh" --no-systemd --wait --workdir "$REPO_ROOT" test-fail "$art_fail" -- bash -c 'echo boom >&2; exit 17' || rc=$?
[ "$rc" -eq 17 ] || fail "run-unit --wait returned $rc, want 17"
[ "$(cat "$art_fail/rc")" = "17" ] || fail "run-unit rc file != 17"
grep -qx 'boom' "$art_fail/out.log" || fail "run-unit out.log missing stderr"
pass "run-unit.sh captures unit/cmd/start/end/rc/out.log and preserves nonzero exit codes"

# Optional live systemd-run --user integration arm (explicitly distinguishes PASS vs SKIP).
if command -v systemd-run >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
    art_sd="$SCRATCH/art-sd"
    unit="chan-round-ops-test-$$"
    ROUND_OPS_DIR="$OPS" ROUND_DEVSERVER_SERVICE=none \
        GUEST_GATE_QUIET_SECS=0 GUEST_GATE_POLL_SECS=1 GUEST_GATE_MIN_AVAIL_GB=0 GUEST_GATE_MAX_FGLOAD=9999 \
        bash "$SCRIPT_DIR/run-unit.sh" --wait --workdir "$REPO_ROOT" "$unit" "$art_sd" -- \
        bash "$SCRIPT_DIR/heavy.sh" j-sd bash -c 'echo "inv=${INVOCATION_ID:-none} poll=${GUEST_GATE_POLL_SECS:-unset}"'
    [ "$(cat "$art_sd/rc")" = "0" ] || fail "live systemd-run unit failed: $(cat "$art_sd/out.log")"
    grep -q '^inv=[0-9a-f]\+ poll=1$' "$art_sd/out.log" || fail "systemd-run unit missing INVOCATION_ID or GUEST_GATE_* forwarding: $(cat "$art_sd/out.log")"
    pass "run-unit.sh + heavy.sh live systemd-run --user arm (real INVOCATION_ID + GUEST_GATE_* forwarding verified)"
else
    printf 'SKIP: live systemd-run --user arm (user systemd bus unavailable in this environment)\n'
fi

printf 'ALL ROUND OPS TESTS PASSED\n'
