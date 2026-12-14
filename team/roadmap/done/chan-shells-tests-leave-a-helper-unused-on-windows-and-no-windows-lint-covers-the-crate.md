# chan-shell's tests leave a helper unused on Windows, and no Windows lint covers the crate

Status: shipped in v0.139.0: gated the `resolved` AppImage test helper with `#[cfg(not(windows))]`, probed a process-unique absent Windows pipe in `control.rs`, and added `chan-shell` to `CHAN_WINDOWS_TEST_CRATES` (`a509178ce`, `63d443be6`, `053eef135`, `c0e8b3856`, merged at `d8ad6e61c`), verified with `make windows-cross-check`, native Windows CI (`ci-windows`), and the local Windows 11 VM (`chan-shell` 165/165); closed at [v0.139.0](../../release/release-v0.139.0.md).

## What is there now

Read on `main` at `e56144933`; nothing was run on this tree.

- The test helper `resolved` (`crates/chan-shell/src/lib.rs:241`) is called only from tests gated `#[cfg(not(windows))]` or `#[cfg(unix)]`, so a Windows build of the crate's tests leaves it unused, and clippy with warnings denied stops on it. The v0.138.0 documents lane met that failure in a Windows GNU clippy of chan-shell's lib tests on two candidate tips (`fa822dac1`, `d9cd88329`) and recorded it as pre-existing.
- CI's Windows lint does not reach the crate. `make check-windows-test-target` runs `cargo clippy --tests --target x86_64-pc-windows-gnu` over `CHAN_WINDOWS_TEST_CRATES` (`Makefile:40`: chan-workspace, chan-server, chan-library, chan-winpipe, chan-desktop), which leaves chan-shell out; so no CI run has gone red on it.
- The same list drives the native Windows `cargo test` arm (`Makefile:831`), so adding chan-shell to it also runs the crate's tests on the Windows runner.

## Desired contract

- `resolved` carries the same gate as its callers, and chan-shell's tests build clean for Windows with warnings denied.
- chan-shell is in `CHAN_WINDOWS_TEST_CRATES`, linted for Windows and tested on the Windows runner as the other crates are; a test that cannot run there is gated with the reason in a comment.

## Acceptance

1. `cargo clippy -p chan-shell --tests --target x86_64-pc-windows-gnu --no-deps -- -D warnings` fails before the change and passes after it.
2. A CI run on the change shows chan-shell in the Windows lint and in the Windows test arm, green.

## Landed

Landed on `main` at `d8ad6e61c` (changes `a509178ce`, `63d443be6`, `053eef135`, `c0e8b3856`). `crates/chan-shell/src/lib.rs` gates the `resolved` AppImage test helper with `#[cfg(not(windows))]` to match its callers, `crates/chan-shell/src/control.rs` probes a process-unique absent Windows named pipe in `send_control_request_reports_a_stale_socket_in_plain_words` without touching shared `temp_dir()`, `Makefile` adds `chan-shell` to `CHAN_WINDOWS_TEST_CRATES` (covering both `make check-windows-test-target` and `make ci-windows`), and `.agents/skills/gate/SKILL.md` and `docs/contributing/linux-and-macos.md` stay in lockstep. Verified locally with `cargo fmt --check`, `cargo clippy -p chan-shell --all-targets -- -D warnings`, `scripts/test-socket-sentinel.sh env RUSTFLAGS="-D warnings" cargo test -p chan-shell`, `make check-windows-test-target`, and `make build-matrix-check` (all `RC=0`); the native Windows CI arm will verify execution on the release candidate.

Next: closed.
