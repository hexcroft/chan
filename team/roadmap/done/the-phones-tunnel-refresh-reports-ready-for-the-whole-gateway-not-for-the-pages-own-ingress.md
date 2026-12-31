# The phone's tunnel refresh reports ready for the whole gateway, not for the page's own ingress

Status: shipped in v0.140.0; closed at [v0.140.0](../../release/release-v0.140.0.md). Prior status: accepted for v0.138.0 by the owner on 2026-12-04 as a follow-up row from the phone lane ("Add the seven rows"); not started, and not built in this round's phone lane. Moved to v0.139.0 at the v0.138.0 GA on 2026-12-09, not started in v0.138.0. Moved to v0.140.0 by the owner on 2026-12-09, after the v0.138.0 GA, its state unchanged ("everything else moves to v0.140").

## What is asked

After a wake, a page on a gateway with two WireGuard ingresses becomes ready when its own ingress answers, and is told it cannot reload only when its own ingress stays silent.

## What exists today, by reading

- On main the phone's refresh after a wake is a stub: `can_refresh_tunnels()` is false outside tests and `refresh_tunnel` answers at once (`mobile/common/src/wireguard.rs`). [The tunnel refresh row](the-phone-apps-do-not-call-the-tunnel-refresh-after-a-wake.md) builds the call on its branch, `v0138/phone-refreshcall` (93d054abd), not yet merged; what follows reads that branch.
- There `refresh_gateway` is ready when every ingress answers, or when its wait (12 s, `REFRESH_WAIT` in `mobile/common/src/mobile_auth.rs`) ends with at least one answered and none failed. The readiness is gateway-wide: a page on the silent ingress is reported ready at 12 s, and its reload then fails.
- Each call starts its own wait, so while one ingress stays silent every later Retry or Reload on the healthy ingress waits the full 12 s again.
- The owner kept the gateway-wide rule for this round (no regression from before the row) and asked for the page-scoped one as a follow-up.

## To decide

- How a page names its ingress to the refresh (the page's origin maps to one ingress through the roster).
- Whether the partial deadline is stamped on the in-flight refresh, so a recovery on the healthy ingress does not wait the full bound again.

## Acceptance

- With two ingresses, one silent: a page on the answering ingress is ready as soon as it answers; a page on the silent one gets the can't-reload answer at the bound.
- A second Retry on the healthy ingress while the other stays silent answers without a fresh full wait.

## Built

- Merged on `main` at `2a2a68b6d` (`mobile/common/src/{wireguard,mobile_auth,state}.rs`, `mobile/design.md`).
- Per-ingress WireGuard refresh readiness (`mobile/common/src/wireguard.rs`) resolves the page's verified HTTP(S) origin with `ConnectProxy` route ordering parity (including manual DNS and empty-protection fail-closed handling), tracks per-owner claim/warm lifetimes without gateway-wide sibling cancellation, preserves `partial_deadline` on join so a second Retry on a healthy ingress does not start a fresh 12 s wait, clears retry claims on failure to preserve error backoff, and keeps desired route policy separate from live started tunnels so unchanged partial or unsupported gateways do not synthesize `PolicyChanged` eviction.
- Scoped recovery workers (`mobile/common/src/mobile_auth.rs`, `mobile/common/src/state.rs`) bind each command to its registered job and entry foreground/suspend generation, fence gateway and listener recovery events under `recovery_event_lock` with unlocked WebView URL lookups, commit roster-poll suspension before spawning listener retries, validate expected suspend epochs inside listener proof, and keep untargeted gateway-wide events `affectsCurrentPage: false`.
- Verified with `cargo fmt --all --check`, `clippy` and `rustdoc` with warnings denied, 622 passing `chan-mobile` tests under the socket sentinel (including red-before-fix and 26 mutation checks), and independent cross-model reviews. No real-device run recorded yet; optional device confirmation stays alongside the iPad/mobile closeout reading.
