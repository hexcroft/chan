# A remote page can navigate the phone WebView to any address

Status: accepted for v0.138.0 by the owner on 2026-12-04 as a follow-up row from the phone lane ("Add the seven rows"); not started, and not built in this round's phone lane. Moved to v0.139.0 at the v0.138.0 GA on 2026-12-09, not started in v0.138.0. Moved to v0.140.0 by the owner on 2026-12-09, after the v0.138.0 GA, its state unchanged ("everything else moves to v0.140"). Moved back to v0.139.0 by the owner on 2026-12-13, not started ("yes the 2 items you suggested: The phone navigation filter and direct token storage").

## What is asked

The phone apps' single WebView goes only where the app sends it: the launcher, a connected gateway's pages, and the direct devservers a connect accepted. A page cannot navigate it elsewhere.

## What exists today, by reading

- One webview (`main`) navigates between the launcher and remote origins. Nothing filters its navigations, so a page it loads can send it to any URL.
- Native commands are granted per exact origin at connect, and [the release-build hardening row](the-phone-apps-keep-debug-surfaces-and-wide-permissions-in-release-builds.md) is to narrow the launcher's loopback grant, today every loopback port, to its exact origin. What stays open after it is the navigation: Tauri has no `remove_capability`, so an origin keeps its grant until the app restarts, and a page that navigates the WebView to a granted origin gets that origin's commands. The hardening row narrows grants and also lists inspection, event scoping and an Origin check; none of them filters where the WebView navigates.

## To decide

- The allow list's source of truth (the roster's proxy origins, the live direct connections, the launcher's loopback origin) and how a refused navigation is shown: proposed below.

## Decided

- External links open in the system browser (the owner, 2026-12-13: "external links open in the system browser"). A main-frame navigation to an http, https, mailto or tel address outside the list is cancelled in the WebView and handed to the device's opener through the scheme check `external_open.rs` already makes; any other scheme is cancelled.

## Proposed

The source of the allow list, recommended on 2026-12-13 for the owner, who asked for a recommendation ("for the allow-list i need to recall where this comes from - do recommend"); not decided.

Read on `main` at `0621d246b`: sign-in runs in a platform browser session (`mobile_auth.rs`), so `"main"` shows only three kinds of page: the launcher on the embedded server's loopback origin, a gateway devserver on its proxy origin, entered after the gateway authorizes that roster target (`lib.rs`, before `mint_exact_origin_grant`), and a direct devserver on its base origin, after its connect accepts the token (`grant_direct_origin`).

- The list is a live set of open origins that native code owns. It holds the launcher's current loopback origin, the proxy origin of each gateway devserver native code has entered, and the base origin of each connected direct devserver. Each origin goes in at the step that admits it today, before native code navigates there, and comes out when its gateway signs out or is removed, or when its devserver row is deleted or its address moves to another origin.
- The process's minted grants (`minted_origins`) are not the list. Tauri cannot take a grant back, so that set keeps removed devservers and the launcher ports the listener left, and allowing them is the hole this row closes. A direct devserver over http on this device earns no grant but is still a page the WebView must reach.
- The gateway roster is not the list either: it names devservers that native code has not entered, and a navigation straight to one would skip the gateway's authorization of that target.
- A refused navigation leaves the page where it is, logs a warning and shows nothing in the app. For an external address the system browser opening is what the person sees. A page that redirects to an external address on load would open the browser each time, so the hand-off is limited to one external open in a short interval. The interval is set when the row is built.

## Acceptance

- A page that navigates the WebView to an origin outside the list stays where it is; on iOS and Android alike, read on a device.
- An external http, https, mailto or tel link opens in the system browser, and the WebView stays where it was; read on both platforms.

Next: the owner's decision on the proposal above.
