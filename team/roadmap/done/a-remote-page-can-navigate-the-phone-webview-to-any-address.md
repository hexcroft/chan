# A remote page can navigate the phone WebView to any address

Status: shipped in v0.139.0: live native navigation filter for `"main"` in `mobile/common/src/navigation.rs`, Android `NavigationGuard.kt`, and restart-only WireGuard reconcile preservation (`d00e54e62`, `43102cb2f`, `189986e29`, merged at `5a9c109ba`; follow-up `f842f3c3c`, `846f3f7fd`, `7cacda675`, merged at `0a497a35d`), verified on the Android API 35 emulator and the iOS simulator (`window.open` stays inert on iOS WKWebView because wry/Tauri has no `on_new_window` on iOS); closed at [v0.139.0](../../release/release-v0.139.0.md).

## What is asked

The phone apps' single WebView goes only where the app sends it: the launcher, a connected gateway's pages, and the direct devservers a connect accepted. A page cannot navigate it elsewhere.

## What exists today, by reading

- One webview (`main`) navigates between the launcher and remote origins. Nothing filters its navigations, so a page it loads can send it to any URL.
- Native commands are granted per exact origin at connect, and [the release-build hardening row](the-phone-apps-keep-debug-surfaces-and-wide-permissions-in-release-builds.md) is to narrow the launcher's loopback grant, today every loopback port, to its exact origin. What stays open after it is the navigation: Tauri has no `remove_capability`, so an origin keeps its grant until the app restarts, and a page that navigates the WebView to a granted origin gets that origin's commands. The hardening row narrows grants and also lists inspection, event scoping and an Origin check; none of them filters where the WebView navigates.

## Decided

- The allow list's source and how a refused navigation is shown, as set out under "The allow list" below. The lead recommended it on 2026-12-13 when the owner asked for one ("for the allow-list i need to recall where this comes from - do recommend"), and the owner accepted it the same day ("yes this makes sense for the allow-list").
- External links open in the system browser (the owner, 2026-12-13: "external links open in the system browser"). A main-frame navigation to an http, https, mailto or tel address outside the list is cancelled in the WebView and handed to the device's opener through the scheme check `external_open.rs` already makes; any other scheme is cancelled.

## The allow list

Read on `main` at `0621d246b`: sign-in runs in a platform browser session (`mobile_auth.rs`), so `"main"` shows only three kinds of page: the launcher on the embedded server's loopback origin, a gateway devserver on its proxy origin, entered after the gateway authorizes that roster target (`lib.rs`, before `mint_exact_origin_grant`), and a direct devserver on its base origin, after its connect accepts the token (`grant_direct_origin`).

- The list is a live set of open origins that native code owns. It holds the launcher's current loopback origin, the proxy origin of each gateway devserver native code has entered, and the base origin of each connected direct devserver. Each origin goes in at the step that admits it today, before native code navigates there, and comes out when its gateway signs out or is removed, or when its devserver row is deleted or its address moves to another origin.
- The process's minted grants (`minted_origins`) are not the list. Tauri cannot take a grant back, so that set keeps removed devservers and the launcher ports the listener left, and allowing them is the hole this row closes. A direct devserver over http on this device earns no grant but is still a page the WebView must reach.
- The gateway roster is not the list either: it names devservers that native code has not entered, and a navigation straight to one would skip the gateway's authorization of that target.
- A refused navigation leaves the page where it is, logs a warning and shows nothing in the app. For an external address the system browser opening is what the person sees. A page that redirects to an external address on load would open the browser each time, so the hand-off is limited to one external open in a short interval. The interval is set when the row is built.

## Acceptance

- A page that navigates the WebView to an origin outside the list stays where it is; on iOS and Android alike, read on a device.
- An external http, https, mailto or tel link opens in the system browser, and the WebView stays where it was; read on both platforms.

## Landed

Landed on `main` at `5a9c109ba` (changes `d00e54e62`, `43102cb2f`, `189986e29`). `mobile/common/src/navigation.rs` owns the live native navigation filter for `"main"`: it admits only the proved launcher loopback origin (`listeners_proved && listener_started && !origin_unproved`), live connected gateway proxy and direct devserver base origins (never `minted_origins` and never unentered roster rows), exact native pages (`about:blank`, `computers_unavailable_url`, `starting_url`), and the workspace app's exact `https` YouTube and Google Maps markdown embed iframe shapes (pinned against `embed.ts`). Off-list main-frame `http`, `https`, `mailto`, and `tel` links cancel in the WebView and open in the system browser through `external_open.rs` with a 2-second rate limit (`ExternalOpenGate`), except loopback hosts, parked remote origins, and links carrying a `t` query parameter on chan's own known/minted/boot-seeded origins, which are refused in place without leaking secrets or URL payloads to logs. Async opens are fenced by connection serial and policy generation before `window.navigate`, retiring a connection returns `"main"` home (or to the native Computers page when listeners are unproved), and `on_main_page_load` acts as a cross-platform backstop. On Android, `ChanAndroidBridge.kt` wraps wry's `WebViewClient` in `NavigationGuard.kt` via `ui.post` to block disallowed subframes without reaching the external opener, answer disallowed main-frame requests (including `<form method="POST">` and `http://tauri.localhost/`) with HTTP 204 before wry sees them, and clear WebView history on home pages. Verified with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test -p chan-mobile --lib` (523 passed) and `cargo test -p chan-android --all-targets` under `scripts/test-socket-sentinel.sh`, Android `cargo check --target x86_64-linux-android`, Kotlin compile + JVM `NavigationGuardTest` (8/8), and a live Android API 35 emulator red/green proof (`base_red_assert` GET+POST, 6 off-list refusals, `post_form` 0 TCP hits, subframe `tel:`/`mailto:`, native reload, same-process 2s rate-limit, and external Chrome/YouTube `?t=42s`/Gmail/Dialer/`window.open` handoffs, `rc_emu=0`); iOS device/simulator readings stay for the macOS readings document on the release candidate.

Next: closed.
