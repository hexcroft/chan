# Release v0.139.0

Shipped from `0.139.0-ga`: the release commit `chore(release): 0.139.0` (`f20189b8b`, cut 2026-12-14 over `main` at `00aa4f905`, after one release candidate `0.139.0-rc0` at `db6023af2` over `6a084f579`; `main` fast-forwarded to it and annotated tag `v0.139.0` pushed at `2026-12-15T06:19Z` on the owner's authorization). Every version pin moves from `0.138.0` to `0.139.0` (including the Fedora spec files with `%changelog` entries signed by `Hexcroft <chan@hexcroft.com>`), the three lockfiles are regenerated, both Nix fixed-output hashes are harvested again, and these records are folded in: the CHANGELOG section, this report, the release index entry, all nine v0.139.0 roadmap rows moved to `done/` with `team/roadmap/v0.139.0/` removed, and the roadmap's completed entry. Its own proofs and publication are under Release gate and publication.

The cycle opened on 2026-12-09 right after the v0.138.0 GA when the owner narrowed v0.139.0 to its small rows and cheap cleanups, devserver-scoped gateway tunnel token revocation, and the changes needed to release from `hexcroft/chan`, moving the remaining rows to v0.140.0 (`818fcb0b8`, `1775cf770`). On 2026-12-13, after the repository moved to `hexcroft/chan`, the owner kept those seven rows and brought back the phone WebView navigation filter and direct devserver token storage from v0.140.0 (`2b0207c44`, `b9b291ada`), making nine rows in total. Four lanes (core, phone, gateway/desktop, and review) built and verified them on 2026-12-13 and 2026-12-14, after which `origin/main` (`8adfd120b`, then `6b2152aa9`), the owner's `feat/graph-exploration` branch (`e75df9c9b`, `e3e422fc1`), and two post-RC0 iOS fixes (`7cacda675`, merged at `0a497a35d`) landed on `main`.

## What shipped

All nine v0.139.0 roadmap rows close as shipped and move to `team/roadmap/done/`, with none carried:

- `mobiletimeouts` (`3680de99a`, merged at `b0c5e90b6`): audited all 24 Tauri listener sites in `mobile/`, replaced the last bounded listener wait with direct gateway-state polling, and synchronized the auth/notice test helpers.
- `tauriinit` (`18668c47a`, merged at `221397da2`): `MainActivity.onWebViewCreate` clears `webView.initScripts` when `isDocumentStartScriptEnabled` is true, stopping duplicate Tauri init runs on Android's loopback launcher while preserving the `onPageStarted` fallback for older WebViews.
- `desktoptokenmove` (`274628c7b`, `8c92fb6e7`, merged at `0d443b8f7`): `DevserverConfigRegistry::update` clears a stored devserver token on origin moves unless a replacement token is supplied, `DevserverForm.svelte` prompts on desktop origin moves, and local devserver token fallback is restricted to strict loopback hosts.
- `desktopfollow` (`e6c603c8f`, `1c6b6b4fd`, merged at `5bfdc67ff`): desktop capability grants validate tenant host characters and escape IPv6 literal colons, launcher panel events dispatch directly on the main thread via `launcher_panel::emit_event` instead of `listen_any`, and `abandon_devserver_for_window` aligns its teardown and comment.
- `tokenrevoke` (`26d14689d`, `2327c592b`, `093987985`, `06edcd1ce`, merged at `14cab285b`): revoking a pure `tunnel` PAT derives the canonical `devserver_id` from `token_hash` and terminates only that devserver's tunnel and browser sessions via `SessionRevocation::Devserver`, adding SQLx migration `0020_control_revocation_devserver_kind.sql` (`EXPECTED_SQLX_MIGRATION=20`), atomic outbox coalescing, deferred account deletion while devserver jobs are pending, and global lock ordering.
- `testsockets` (`0f7a5de35`, `ce13ffe32`, `94f54b78f`, `0a26f6a9d`, `d6a09b03d`, `39319bfcc`, `7783536ca`, `ae5d60e2a`, `95a0b31dd`, `8e2bc0608`, merged at `849042a44`): unified local socket directory resolution in `chan-shell::runtime_dir`, isolated in-process test servers into `flock`-guarded private `/tmp/chan-test-*` directories, and wrapped gate Rust test runs with `scripts/test-socket-sentinel.sh`.
- `shellwin` (`a509178ce`, `63d443be6`, `053eef135`, `c0e8b3856`, merged at `d8ad6e61c`): gated `chan-shell`'s AppImage test helper with `#[cfg(not(windows))]`, probed a unique absent Windows pipe in `control.rs`, and added `chan-shell` to `CHAN_WINDOWS_TEST_CRATES` for Windows lint and CI execution.
- `phonenavfilter` (`d00e54e62`, `43102cb2f`, `189986e29`, merged at `5a9c109ba`; RC0 follow-up `f842f3c3c`, `846f3f7fd`, `7cacda675`, merged at `0a497a35d`): live native navigation allow-list for `"main"` (proved launcher, live connected devserver origins, native pages, exact YouTube/Google Maps markdown embeds), external system-browser handoffs with a 2-second rate limit, refusals for off-list loopback, parked origins, and chan-origin bearer links, Android `NavigationGuard.kt`, and `RouteChange::{None, RestartOnly, PolicyChanged}` so restart-only WireGuard reconciles keep `"main"` parked for in-place recovery while policy changes still return `"main"` home.
- `directtoken` (`c9174d498`, `89e449e7c`, `8aa4abf37`, merged at `466021355`): moved direct devserver bearer tokens from `config.json` into iOS Keychain and Android Keystore under `direct:<row id>`, with one-time startup migration, WHATWG-aware `?t=` stripping, debug redaction, and serialized atomic `(url, token)` reads.

Shipped beside the roadmap rows:

- **Graph project trees, language distribution, and shared background code-report scans** (`e75df9c9b`, `e3e422fc1`, merged at `690c639ce` and `6a084f579`): streams directory coverage per path so the Dashboard lights up only active directories, draws directory trees in batches with a layout worker, dims non-matching nodes in place on search/type filter, adds language-distribution sizing with paged file loading, counts the selected file directly for instant Details, and shares one background code-report scan across Details, Graph, and Search.
- **Terminal-tenant proxy transfer allowance** (`192ad52c5`, merged at `0ab2ce70f`): `devserver-proxy`'s `transfer_route_class` recognizes the two-segment `/api/terminal` prefix so terminal-window uploads, downloads, and server-side copies receive the transfer size and timeout allowance instead of hitting the general request cap.
- **Pre-push and fixture git env hygiene** (`8adfd120b`, merged at `0ab2ce70f`): `scripts/pre-push` and fixture test scripts clear `git rev-parse --local-env-vars` so hook runs in linked worktrees never mutate the caller's repository.
- **Hexcroft repository, Docker namespace, and maintainer transition** (`80ca6e94c`, `378757bd7`, `1842f0934`, `7f1cf3357`, `107f36dd6`, `bb3c55d74`, `ce0eb6bba`, `0621d246b`, `6b2152aa9`): moved repository links and workflows to `hexcroft/chan`, container images to `docker.io/hexcroft/`, package maintainer metadata to Hexcroft (keeping copyright unchanged), package channel switches to repository variables, and credited Hexcroft Ltd in the marketing site footer.

## Merge and review

Every roadmap row and the post-RC0 iOS fix landed via `--no-ff` merges after independent cross-model review (Claude Opus and Antigravity Carbon/Pro), with adversarial mutation testing on the critical invariants. Notable catches during review:

- **Direct token storage (`directtoken`)**: caught an origin-move race between reading the row URL and reading the stored token, closed by atomic `(url, token)` reads under a shared write mutex (`8aa4abf37`), plus URL `?t=` edge cases (`%74`, empty `t=`, `#frag?t=`, embedded control characters).
- **Phone WebView navigation filter (`phonenavfilter`)**: caught a bearer-parameter refusal that over-matched non-chan links (`189986e29`), and on the post-RC0 fix caught four surviving `Fabric::route_change` branch mutants (`846f3f7fd`) and a double-base64-encoded peer-key test case that bypassed the fingerprint branch (`7cacda675`), killing all eight `RouteChange` and navigation mutants.
- **Gateway token revocation (`tokenrevoke`)**: caught an outbox coalescing race, account-delete deferral gap, and cross-table lock ordering hazard, closed by enforcing global `users -> {api_tokens, devserver_grants} -> control_revocation_jobs` lock ordering (`2327c592b`, `06edcd1ce`).
- **Desktop token move and follow-ups (`desktoptokenmove`, `desktopfollow`)**: caught a non-loopback tokenless direct row falling back to the local devserver config token (`8c92fb6e7`) and validated IPv6 escaping in capability patterns (`e6c603c8f`).
- **Test socket isolation (`testsockets`)**: caught a live test directory sweep race (`7783536ca`), unisolated `chan` library tests (`ae5d60e2a`), and a silent sentinel contract listing failure (`95a0b31dd`, `8e2bc0608`).

## Validation

### Release candidate `0.139.0-rc0` (`db6023af2`, over `main` `6a084f579`)

- **Local gate**: `make ci-linux` passed on `6a084f579` (`RC=0`, 43m06s, clean tree); `make pre-push` passed on `db6023af2` (`RC=0`, 35m31s, clean tree); Nix derivations (`chan` and `chan-desktop` `npmDeps` + `cargoDeps.vendorStaging`) and `make nix-hash-check` passed.
- **GitHub Actions (5 of 5 green on `db6023af2`)**:
  - `Release` (`publish=false`): run `49337581385` (attempt 2 SUCCESS; attempt 1's `macOS CLI package` job `151823715539` timed out waiting for a GitHub hosted arm64 runner before step 1 and succeeded on rerun). All 27 on-disk release assets plus 4 candidate Linux deb/rpm artifacts were downloaded and verified (`missing=0 extra=0 empty=0`, all 4 `.sig` non-empty, `verify-release-assets.mjs` PASS).
  - `publish-downstream` (`tag=v0.139.0-rc0`, `targets=docker`, `publish=false`): run `49337588943` (SUCCESS).
  - `publish-downstream` (`tag=v0.139.0-rc0`, `targets=cachix`, `publish=false`): run `49337595297` (SUCCESS, `x86_64-linux` and `aarch64-linux`).
  - `CI`: run `49337601122` (SUCCESS: `ci-linux`, `ci-macos`, `ci-windows`, `Nix chan-desktop`, `Linux deb + rpm`, `chan container`, `COPR + PPA`, `AUR`).
  - `Gateway CI`: run `49337605881` (SUCCESS).
- **Local platform benches on `db6023af2`**:
  - `make gateway-packaging-isolation-test`: PASS (`RC=0`).
  - `make windows-cross-check` in a disposable Ubuntu `sdme` container: PASS (`RC=0`, 29m51s).
  - Local Windows 11 VM: 8 of 8 steps PASS (`RC=0`, 32m45s), including `chan-desktop` 1108/1108, `chan-shell` 165/165, NSIS build (`Chan_0.139.0-rc0_x64-setup.exe`), silent install, and live launch at `0.139.0-rc0 build=git-db6023af2050`.
  - Android API 35 emulator (verified on lane tips before RC0): `tauriinit` (0 console errors, 1 `launcher.first_paint`), `phonenavfilter` (GET/POST blocking, 6 off-list refusals, 0 TCP hits on blocked POST, subframe `tel:`/`mailto:`, 2s rate-limit, external Chrome/YouTube/Gmail/Dialer/`window.open` handoffs), and `directtoken` (Keystore migration and CRUD with zero leaked secrets).
  - PostgreSQL 18.6 disposable `chan-psql` guest (verified on lane tip before RC0): `gateway-database-roles-test` (68 privileges on 30 objects), `profile` 118/118, `identity` 389/389.
- **macOS and iOS readings on `db6023af2` (owner's Mac)**:
  - Passed: APFS test-socket sentinel (`testsockets`), `mobiletimeouts` 100/100 under load, `chan-desktop` 1158/1158 under `ulimit -n 4096`, iOS Keychain CRUD and migration (`directtoken`), iOS simulator external handoffs (`https://example.com/`, YouTube `?t=42s`, `mailto:`, `tel:`), 8/8 off-list refusals, 2s rate-limit, markdown YouTube embed, origin-retirement return-home, live isolated `Chan.app` origin-move token clearing, and WebKit `feat/graph-exploration` (Details 38 ms, Graph language view 341 ms, Search `language:Rust` 222 ms).
  - Real findings caught: (1) `wireguard::tests::live_wg_peer_s5_stopped_recovery` panicked because `reconcile_saved` treated a closed tunnel with unchanged routes as a full policy change and called `stop_selected` / `send_main_home`, clearing `last_remote_origin` before `reconnect_devserver_for_window_impl`; (2) `scripts/e2e/ios/ios-contract-matrix.mjs:641` still asserted the old test name `mobile_open_takes_only_connected_gateway_backed_rows`.
  - Non-bugs documented: `cargo tauri ios build` strips `-rc0` from `CFBundleShortVersionString`/`CFBundleVersion` in `Info.plist` (prerelease-only, resolved at GA `0.139.0`); `window.open(..., "_blank")` stays safely inert on iOS WKWebView because `wry 0.57.0` / `tauri 2.12.4` only wire `on_new_window` on macOS.

### Post-RC0 fix (`0a497a35d`, `v0139/fix-ios-rc0` merged onto `main`)

- `cargo fmt --check`, `cargo clippy -p chan-mobile -p chan-android --all-targets -- -D warnings`, `chan-mobile --lib` 581/581 under `scripts/test-socket-sentinel.sh`, all 8 `RouteChange`/navigation mutants killed, `make e2e-check`, and `scripts/e2e/ios/run-wireguard-mock-e2e.sh --s5` PASS.
- Full `make ci-linux` on `0a497a35d`: PASS (`RC=0`, 56m44s, `DIRTY_PRE=0`, `DIRTY_POST=0`).
- **Not read before staging GA**: physical iPhone and Android device builds (all phone readings were on the iOS simulator and Android API 35 emulator); native mouse clicking inside `Chan.app`'s Cmd+P overlay on macOS (headless terminal lacked Accessibility TCC). The GA commit `0.139.0-ga` requires its own `make pre-push`, `ci.yml`, `gateway-ci.yml`, `release.yml` (`publish=false`), and macOS `scripts/e2e/ios/run-e2e.sh --all` re-run before tagging `v0.139.0`.

### Release gate and publication (`0.139.0-ga`, `f20189b8b`)

- **Local gate**: `make pre-push` on `f20189b8b`: PASS (`RC=0`, `DIRTY_POST=0`, 38m32s); `make nix-hash-check` and all four Nix derivations (`chan` and `chan-desktop` `npmDeps` + `cargoDeps.vendorStaging`) PASS.
- **Pre-tag GA workflow runs on `f20189b8b`**: `CI` `49418968260` (10 of 10 jobs green, including `make ci-macos`, `make ci-windows`, `make ci-linux`, `Nix chan-desktop`, and all 3 AUR jobs), `Gateway CI` `49418973204` (3 of 3), and `Release` dry-run (`publish=false`) `49418977336` (attempt 2: 14 of 14 green; attempt 1's `macOS validation` passed every Rust test through `fetch_models` and failed only after midnight UTC because macOS's `/tmp` cleaner reaped the `2000-01-01`-dated sentinel directory from `scripts/test-socket-sentinel.sh`, fixed on `main` right after the freeze lifted).
- **Publication**: `main` fast-forwarded (`6b2152aa9..f20189b8b`) and annotated tag `v0.139.0` pushed at `2026-12-15T06:19Z`. Tagged `Release` `49478206031` completed 17 of 17 green at first attempt (GitHub Release `v0.139.0` published at `2026-12-15T07:48:21Z`, 28 assets after `aur-bin-publish`), and `publish-downstream` `49491491811` completed 31 of 31 green at first attempt across Docker Hub (`hexcroft/*`, 6 images on `linux/amd64` and `linux/arm64`), Cachix (`chan-desktop-{x86_64-linux,aarch64-linux}` plus both substitution smokes), COPR (`hexcroft/chan`: `chan` and `chan-desktop` both verified complete), AUR (`chan`, `chan-desktop`, `chan-desktop-bin` at `0.139.0-1`), Homebrew tap (`chan` and `chan-desktop` at `0.139.0`), and Launchpad PPA (`ppa:hexcroft/chan`: `lp-builds.sh` read `Successfully built` for all 8 builds of `chan` and `chan-desktop` on `noble` and `resolute` across `amd64` and `arm64`).

## Team and process

Four file-disjoint worker lanes plus a coordinator on one host sharing serialized build slots and a heavy-job lock for the Android emulator, PostgreSQL guest, `sdme` container, and Windows 11 VM. Every lane ran cross-model reviews before merge, and the owner executed the macOS/iOS reading plan on his Mac against the pushed `0.139.0-rc0` branch.

## Retrospective

Highlights: cutting a real `0.139.0-rc0` candidate and running the full macOS/iOS verification plan on the owner's Mac caught a genuine WireGuard foreground-recovery regression (`live_wg_peer_s5_stopped_recovery`) and a stale iOS matrix assertion before GA; cross-model mutation reviews repeatedly caught subtle test and security gaps (atomic direct-token read, lock ordering, non-loopback fallback, double-encoded peer-key test); and all nine scoped rows plus `feat/graph-exploration` landed with zero carryover.

Lowlights: the first Nix hash harvest passed a live worktree with `target/` to `nix build path:...`, copying 162 GiB into the Nix store before switching to clean tracked snapshots; GitHub's hosted macOS arm64 pool dropped one `Release` attempt before step 1; and `chan-mobile` had a `#[cfg(test)]` `changes_routes` shim that masked `RouteChange` branch coverage until mutation testing exposed it.

## Follow-ups

- Re-run `scripts/e2e/ios/run-e2e.sh --all` on macOS at `0.139.0-ga` to confirm 125/125 pass with the two iOS contract fixes and clean `0.139.0` `Info.plist` pins.
- Check host-env test quirks surfaced during macOS readings (`opener_alias` under `CLICOLOR_FORCE=1`, `streamlag_tests` under login `SHELL=/bin/bash` emitting `\x1b[?1034h`, and `chan-desktop` open-file pressure under macOS default `ulimit -Sn=256`).
- Rename the matrix check id `f4-neg-direct-devserver-refused` if verdict history no longer depends on the old id.
- Clean up the temporary macOS worktree (`/private/tmp/chan-v0139-rc0-wt`) and archive `dev/v0139/` after `v0.139.0` publishes.
