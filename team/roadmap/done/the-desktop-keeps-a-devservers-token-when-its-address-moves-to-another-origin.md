# The desktop keeps a devserver's token when its address moves to another origin

Status: shipped in v0.139.0: cleared the stored devserver token on origin moves in `DevserverConfigRegistry::update`, applied the origin-move prompt in `DevserverForm.svelte`, and gated local devserver token fallback on strict loopback hosts (`274628c7b`, `8c92fb6e7`, merged at `0d443b8f7`), verified on Linux, Windows 11 VM (`chan-desktop` 1108/1108), and macOS (`chan-desktop` 1158/1158 plus live isolated `Chan.app`); closed at [v0.139.0](../../release/release-v0.139.0.md).

## What is asked

Editing a desktop devserver row so its address points at another origin (scheme, host or port), with no token pasted, clears the stored token and asks for the new devserver's token, as the phone app does since this round.

## What exists today, by reading

- The desktop's devserver registry (`update` in `desktop/src-tauri/src/config.rs`, behind `PUT /api/library/devservers/{id}`) keeps a stored token whenever the edit leaves the token blank; only `clear_token` removes it.
- So an address edit to another machine sends the old devserver's bearer token to whatever answers the new address: the first probe (`/api/devserver/info`) carries no token, and the workspace fetch that follows it, once the new address answers with a matching protocol, carries the old one (`desktop/src-tauri/src/main.rs`).
- The phone's registry (`mobile/common/src/config.rs`) now compares the dialed origin before and after the edit and clears the token on a move; its form asks for the token. The owner decided both apps should behave this way (decision 3 of the phone lane).

## Acceptance

- A label or path edit keeps the token; an edit that moves the origin with no token clears it; a pasted token wins. Registry tests pin all three, and the launcher form asks for the token on a move.

## Landed

Landed on `main` at `0d443b8f7` (changes `274628c7b`, `8c92fb6e7`). `DevserverConfigRegistry::update` in `desktop/src-tauri/src/config.rs` now compares canonical origins (`direct_origin_of`) and clears the stored token on an origin move unless a replacement token is supplied, matching the phone registry while keeping same-origin label, script, auto-hide, and path edits intact. `DevserverForm.svelte` applies the origin-move prompt to desktop edits of tokened rows (accepting a pasted `?t=<token>`, an explicit `?t=` clear, or moves of tokenless rows), and `select_direct_connect_credentials` in `desktop/src-tauri/src/main.rs` gates the local devserver config token and live port fallback on strict loopback hosts (`devserver::is_loopback_host`) so a tokenless non-loopback row never reads or sends the local machine's bearer token. Verified with desktop registry/connect/loopback unit tests (85 passed), mounted launcher form tests (`DevserverForm.test.ts`, `DevserverForm.mobile.test.ts`), `cargo fmt --check`, `cargo clippy -p chan-desktop --all-targets -- -D warnings`, `make web-check`, and `make check-windows-test-target`.

Next: closed.
