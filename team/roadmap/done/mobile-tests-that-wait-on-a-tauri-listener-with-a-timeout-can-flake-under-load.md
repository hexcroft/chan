# Mobile tests that wait on a Tauri listener with a timeout can flake under load

Status: shipped in v0.139.0: replaced the remaining bounded Tauri listener wait in `rostered_unauthorized_returns_before_its_row_policy_lock_is_released` with direct gateway-state polling and synchronized test event helpers (`3680de99a`, merged at `b0c5e90b6`), verified across 100/100 parallel runs on Linux and macOS; closed at [v0.139.0](../../release/release-v0.139.0.md).

## What is asked

The chan-mobile tests that wait for a Tauri event through a Rust listener with a bounded wait, and those one emitter thread away from that shape, are converted to a witness that cannot be parked, before they flake.

## What exists today, by reading

- This round's phone lane fixed a test that flaked because Tauri parks an emit that meets another thread's emit until a later emit finds a Rust handler; a listener plus timeout then times out.
- The review listed the same shape elsewhere in `mobile/common/src`: `mobile_auth.rs` `assert_ready_without_refresh` (a Tauri worker and the test thread both emit, against a 2 s wait), and single-emitter listener-plus-timeout waits in `mobile_auth.rs` and `lib.rs`. Others emit on the test thread and read with `recv` or `try_recv` and are deterministic today.
- Related, fixed in this round: the embedded listener probe's impostor test closed with unread request bytes and reset the connection under load.

## Acceptance

- Each listed test observes the event through a witness that does not depend on Tauri's emit parking, and passes repeated runs under parallel load.

## Landed

Landed on `main` at `b0c5e90b6` (change `3680de99a`). An audit of all 24 Tauri listener sites in `mobile/` found that the `mobile_auth.rs` sites named above (`assert_ready_without_refresh` and recovery waits) and the abandon test had already been closed before the v0.138.0 GA (`93d054abd`, `c45a9ac49`, `ff5b40afb`), leaving one bounded listener wait: `rostered_unauthorized_returns_before_its_row_policy_lock_is_released` (`mobile/common/src/lib.rs`). That test now polls `state.gateway_manager.view(gateway_id).is_none()` directly under the same deadline, and the `auth_events` and `notices` test helpers (`mobile/common/src/gateway.rs`) emit a synchronous registration control event so a parked listen cannot let an absence assertion pass vacuously. Under a contending Tauri noise emitter, the old test timed out 13 of 30 runs while the new test passed 30 of 30; deferring the 401 cascade past the deadline fails the new assertion; the converted test passed 100 of 100 runs beside a looping `chan-mobile` suite, and the full `chan-mobile --lib` suite passed (462 passed, 0 failed, 1 ignored).

Next: closed.
