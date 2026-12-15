# shellcheck shell=bash
# Normalize runner environment variables for builds, tests, and gates in a
# multi-agent round. Source this file; do not execute it directly.
#
# Usage:
#   source scripts/round/env.sh [WORKTREE] [LANE_ID]
#
# Effects:
#   - Unsets CLICOLOR_FORCE, FORCE_COLOR, and CLICOLOR so clap --help CLI
#     tests do not receive ANSI escapes from color-forcing agent runners.
#   - Unsets CLAUDECODE, CLAUDE_CODE, and AI_AGENT so Vitest uses its
#     default reporter rather than hiding passing-test warnings.
#   - When WORKTREE is supplied, puts WORKTREE/.build-tools/tauri-cli/bin
#     ahead of ${CARGO_HOME:-$HOME/.cargo}/bin in PATH so Gradle and
#     `cargo tauri` pick the pinned Tauri CLI rather than a global binary.
#   - When LANE_ID is supplied, creates an owner-only 0700 directory under
#     /tmp/chan-r-<lane> (short enough for Linux/macOS 104-108 byte Unix
#     socket sun_path limits) and exports TMPDIR.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "env.sh: source this script rather than executing it: source $0 [WORKTREE] [LANE_ID]" >&2
    exit 2
fi

unset CLICOLOR_FORCE FORCE_COLOR CLICOLOR
unset CLAUDECODE CLAUDE_CODE AI_AGENT

_round_wt="${1:-}"
_round_lane="${2:-}"

if [ -n "$_round_wt" ]; then
    _round_cargo_bin="${CARGO_HOME:-$HOME/.cargo}/bin"
    _round_tauri_bin="$_round_wt/.build-tools/tauri-cli/bin"
    export PATH="$_round_tauri_bin:$_round_cargo_bin:$PATH"
fi

if [ -n "$_round_lane" ]; then
    case "$_round_lane" in
        *[!A-Za-z0-9._-]*)
            echo "env.sh: invalid LANE_ID '$_round_lane' (use only A-Za-z0-9._-)" >&2
            unset _round_wt _round_lane _round_cargo_bin _round_tauri_bin
            return 2
            ;;
    esac
    if [ "${#_round_lane}" -gt 20 ]; then
        echo "env.sh: LANE_ID '$_round_lane' exceeds 20 characters (keeps TMPDIR under sun_path limits)" >&2
        unset _round_wt _round_lane _round_cargo_bin _round_tauri_bin
        return 2
    fi
    _round_tmp="/tmp/chan-r-$_round_lane"
    if ! mkdir -p "$_round_tmp" || ! chmod 700 "$_round_tmp"; then
        echo "env.sh: failed to prepare private TMPDIR $_round_tmp" >&2
        unset _round_wt _round_lane _round_cargo_bin _round_tauri_bin _round_tmp
        return 1
    fi
    export TMPDIR="$_round_tmp"
fi

unset _round_wt _round_lane _round_cargo_bin _round_tauri_bin _round_tmp
