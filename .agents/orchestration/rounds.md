# Running multi-agent rounds

Operational runbook for multi-agent delivery rounds on chan. The Team Work provisioning contract (`cs terminal team`) lives in [teams.md](teams.md), the standing multi-agent safety rules live in [../playbook.md](../playbook.md), and the product lifecycle (roadmap, release candidates, GA close) lives in [`team/README.md`](../../team/README.md). This page defines how a round is staffed, delegated, recycled, verified, and protected on a shared host.

## Roles and delegation

Keep every main seat focused on judgment, coordination, and integration rather than grinding through long file reads or multi-minute commands inside its own context window.

| Role | Responsibility | Writes code? |
| --- | --- | --- |
| Host | Scope, surveys, external-host readings, push/GA auth | No |
| Lead | Plan, orders, contract checks, triage, merges, RC | Docs/pins only |
| Build lane | File-disjoint implementation + scoped own-gate | Assigned lane |
| TestOps | Heavy benches, guests, VMs, emulators, full gates | Harnesses only |
| Reviewer | Independent cross-model review + mutation proofs | Never on range |

- **Subagent-first execution.** Both the lead and workers split each order into bounded subagent tasks: one module read, one red test, one scoped fix, one log check, or one triage verification. Every subagent brief names the worktree path, base SHA, exact files and line ranges, target change or question, and required evidence. Clean up or terminate finished subagents once their results are integrated so idle sessions do not accumulate.
- **Dedicated TestOps seat.** On rounds with heavy integration surfaces (databases, emulators, VMs, real-browser E2E, or multi-step measurements), assign one dedicated TestOps seat to own heavy benches and isolated full-tree gates (`make pre-push`, `make ci-linux`). Build lanes stay focused on scoped coding and unit proofs, and the lead stays out of multi-minute gate logs. Small rounds may fold TestOps into lead-launched systemd units.
- **Lead boundaries.** The lead writes no lane code and runs no long builds, guests, or full gates inline inside its session. Its own commits are roadmap updates, record commits, and release-candidate version pins.

## Wave 0 preparation

Run four lightweight checks before cutting implementation orders so the round does not stall mid-flight:

1. **Host readiness check.** Before spawning or at Wave 0, verify free disk and `/tmp` tmpfs space, confirm the running kernel matches `/lib/modules` (required for `modprobe loop` in `scripts/e2e/one-cpu-test-series.sh`), inventory available `sdme` rootfs images, and check local VM/emulator disk and license health. Record the verified snapshot and confirmed tool forms in `<bus>/environments.md`.
2. **Hotspot symbol maps.** For large files (above roughly 3,000 lines) in the round's write surface, generate compact symbol and line-range indexes under `<bus>/maps/<file>.md` in Wave 0. Task orders and subagent briefs cite those exact ranges so agents do not burn context reading entire 10,000-20,000 line files repeatedly.
3. **Pre-code contract check.** Before editing code on any large item or any change that adds wire frames, on-disk schemas, lock hierarchies, or cross-crate invariants, the owning lane writes a one-page contract (state model, wire/storage format, lock order, one-release compatibility, and red/green acceptance) and routes it through one fast cross-model check. Fix design mismatches in minutes before writing code.
4. **Two-checkpoint external-host plan.** When verification requires another host (such as macOS, iOS simulators, or physical devices), batch owner-host work into at most two self-contained documents: a Wave 0 measurement document (when upfront benchmarks or shell probes decide design choices) and a candidate verification document at the pushed RC SHA.

## Context monitoring and recycling

Every seat monitors its own context window at every hand-back, at every merge, and at least once an hour.

- **Calibrate per CLI, not a flat percentage.** Agent CLIs auto-compact at different fractions of their nominal context window (some compact near 50% of nominal tokens rather than 90%). Confirm each CLI's token counter and real auto-compaction floor on first observation, record both in `<bus>/environments.md`, and set proactive self-handoff triggers below that floor at clean task or merge boundaries. Keep first auto-compaction as the hard fallback trigger.
- **Self-handoff protocol.** When a seat hits its proactive threshold or first compaction: start nothing new, reach the next verified boundary, commit finished work (or save uncommitted work as a SHA-256-hashed patch), confirm running `systemd-run` units and lock state, and write `<bus>/handoffs/handoff-<Seat>-<n>.md` naming exact SHAs, worktree status, live units, queued pokes, and the exact next steps.
- **Clean recycle.** Workers poke the lead `"ready for recycle"` after writing their handoff; the lead sends the CLI's verified fresh-context command (or restarts the tab) and a continuation poke naming the handoff. The lead recycles itself with `cs terminal restart --tab-name=<lead>` (with no `--command`, preserving the roster command and model) after confirming no session-bound tasks remain.
- **Successor startup.** A recycled seat verifies its model and required skills (`fabler` plus its lane discipline skill), records its new session ID in its journal, reads the newest handoff, `status.md`, `decisions.md`, `environments.md`, and recent bus artifacts by timestamp, and adopts any live `systemd-run` units without duplicating work.

## Survivable long-running operations

A terminal restart kills every child process bound to that PTY or agent session. Never run multi-minute gates, heavy benches, or print-mode reviews as session-bound background commands.

- **Run long jobs in `systemd-run --user` units.** Use [`scripts/round/run-unit.sh`](../../scripts/round/run-unit.sh) to launch `make pre-push`, `make ci-linux`, `heavy.sh` guest/VM/emulator runs, and print-mode cross-model reviews inside a detached user service (`systemd-run --user --nice=10 --collect`). Each unit writes `unit`, `cmd`, `start`, `end`, `rc`, and full `out.log` into its artifact directory on disk, so a seat recycle never cancels an active gate or review and the successor reads the same artifact directory.
- **Bind `heavy.lock` to units, never interactive shells.** [`scripts/round/heavy.sh`](../../scripts/round/heavy.sh) refuses interactive or non-unit invocations by default (requiring systemd's `INVOCATION_ID`, overridable only with `ROUND_ALLOW_DIRECT=1` for dry testing). An idle or dead agent shell can never strand the host-wide heavy lock.
- **Read exit status from disk artifacts.** Never trust a piped command's exit code or a truncated log tail. Read `rc` and grep the full `out.log` beside `HEAD` and clean/dirty tree counts.

## Shared round environment and host protection

Shared round ops helpers live in [`scripts/round/`](../../scripts/round/), parameterized by `ROUND_OPS_DIR` and repo root with zero machine-specific paths:

- **[`scripts/round/env.sh`](../../scripts/round/env.sh)**: source before builds, tests, or gate commands (`source scripts/round/env.sh [WORKTREE] [LANE_ID]`). It unsets `CLICOLOR_FORCE`, `FORCE_COLOR`, and `CLICOLOR` (preventing ANSI escapes in clap `--help` CLI tests under color-forcing runners); unsets `CLAUDECODE`, `CLAUDE_CODE`, and `AI_AGENT` (preventing Vitest from selecting its silent `agent` reporter and hiding console warnings); creates and exports a short owner-only `TMPDIR` under `/tmp` (staying under the 104-108 byte Unix socket `sun_path` limit); and prepends `<worktree>/.build-tools/tauri-cli/bin` ahead of `${CARGO_HOME:-$HOME/.cargo}/bin` so Gradle and `cargo tauri` pick the pinned Tauri CLI rather than a global binary.
- **[`scripts/round/build-slot.sh`](../../scripts/round/build-slot.sh)**: FIFO ticket-queued host build slots running at `nice -n 39 ionice -c 3`, guarded by `/proc/pressure` memory and IO stalls, `ops/measuring`, and `ops/start-paused`. Its tree guard refuses (exit 125) commands targeting the main host checkout outside `dev/`. It scales `CARGO_BUILD_JOBS` dynamically by active slot count (default 4 per slot with 2 slots, 8 when 1 exclusive slot is active, bounded by host CPU count and overridable via `ROUND_BUILD_JOBS`).
- **[`scripts/round/guest-gate.sh`](../../scripts/round/guest-gate.sh)** and **[`scripts/round/heavy.sh`](../../scripts/round/heavy.sh)**: serialize heavy guests, emulators, VMs, and real-browser E2E strictly one at a time host-wide after verifying host memory, foreground runnable load, and live devserver health.
- **Test sockets and Nix snapshots.** Run Rust test targets through `scripts/test-socket-sentinel.sh`. Run local Nix fixed-output hash harvests (`nix build` for `npmDeps` and `cargoDeps.vendorStaging`) against a clean tracked snapshot (`git archive` or a clean detached worktree with no `target/`), never a live worktree with build artifacts.

## Cross-model review routing and resilience

- **Cross-family always.** Every range is reviewed by a model family distinct from its author. Security, authentication, durability, and protocol changes receive dual cross-model review. Every fix round goes to a fresh reviewer that has not seen that range yet.
- **Unanchored review orders.** Write `<bus>/reviews/order-<range>.md` containing only the row contract, work order, `base..tip` commit range, worktree path, raw evidence paths, and review lens. Omit builder conclusions and lead opinions so the reviewer probes the code independently.
- **Pre-authorized fallbacks.** Name fallback reviewers in the round brief before work starts. If a primary reviewer hits a provider content filter or quota limit, route immediately to a fresh cross-family fallback via the print-mode kit without blocking the merge queue.
- **Artifact-first completion checks.** Sandboxed CLIs can drop control-socket pokes silently. Treat timestamped bus artifacts (`reviews/`, `followups/`, `journals/`, and `rc`/`end` stamps) as the authoritative completion signal rather than waiting solely on an incoming poke.
