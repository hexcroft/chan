# The desktop lacks the phone's capability-string check and its forwarded events can be parked

Status: shipped in v0.139.0: validated capability hosts and IPv6 escaping in `runtime_capability.rs`, replaced `listen_any` event forwarding with direct main-thread `launcher_panel::emit_event`, and aligned `abandon_devserver_for_window` (`e6c603c8f`, `1c6b6b4fd`, merged at `5bfdc67ff`), verified on Linux, Windows 11 VM, and macOS; closed at [v0.139.0](../../release/release-v0.139.0.md).

## What is asked

Three desktop follow-ups from the phone lane's reviews, each small:

- The desktop rejects a gateway tenant host that would make an invalid capability string before it reaches Tauri, as the phones now do.
- Events the desktop forwards to launcher panels are delivered when emitted, not parked behind another thread's emit.
- The stale comment about `devserver-abandon` is corrected or the dead event removed.

## What exists today, by reading

- `desktop/src-tauri/src/runtime_capability.rs` rejects only `*` in a capability origin, and the devserver label check reads structure, not characters; a gateway entry whose tenant host carried `(`, `{` or `+` would reach `add_capability` and a Tauri panic. The phones gained a character check this round. Inferred: the trigger needs a gateway the person signed in to, and nothing was run.
- The desktop forwards seven events to launcher panels through Rust `listen_any` handlers (`launcher_panel.rs`, `main.rs`): `auth-changed`, `auth-error`, the launcher notice and the two `devserver-control-*` events among them. Tauri parks an emit that meets another thread's emit until a later emit finds a Rust handler, so a panel can miss an event until the next one arrives. This is the behaviour behind the phone lane's flaky abandon test; mobile has no production Rust listener, the desktop does.
- `devserver-abandon` is not in the forwarded list, so the desktop comment saying it "still fires so the launcher refreshes its row" is stale; the event has no consumer on either host.

## Acceptance

- A test with a tenant host carrying each refused character is rejected before `add_capability`. A forwarded event emitted while another thread emits reaches the panel without a later emit. The comment matches the code.

## Landed

Landed on `main` at `5bfdc67ff` (changes `e6c603c8f`, `1c6b6b4fd`). `desktop/src-tauri/src/runtime_capability.rs` now validates domain hosts against ASCII alphanumerics plus `.`, `-`, and `_`, escapes IPv6 literal colons as `\:` inside `RemoteUrlPattern` with self-match verification, and deduplicates `mint_exact_origin_grant` on the canonical unescaped origin. `desktop/src-tauri/src/launcher_panel.rs` removes `launcher_panel::install` and its `listen_any` forwarding loop in favor of runtime-generic `launcher_panel::emit_event`, delivering serialized payloads directly to mounted launcher panels on the main thread while also publishing them via `app.emit_str`, with all ten production emit sites of `FORWARDED_EVENTS` across `main.rs`, `gateway.rs`, `privacy.rs`, and `window_watcher_wiring.rs` routed through it. `abandon_devserver_for_window` in `desktop/src-tauri/src/main.rs` drops the unused `devserver-abandon` emit and aligns its doc comment with `teardown_devserver_connection`. Verified with capability metacharacter and IPv6 tests, a deterministic Tauri emit-contention test proving immediate launcher delivery before a held listener lock releases, 171 targeted `chan-desktop` tests, `cargo fmt --check`, `cargo clippy -p chan-desktop --all-targets -- -D warnings`, and `make check-windows-test-target`.

Next: closed.
