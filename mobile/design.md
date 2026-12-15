# chan mobile design

The mobile app remembers your computers and gateways on the device. It uses the iOS Keychain or Android Keystore-backed storage for saved credentials. The remote machine owns the terminal sessions. Returning to Computers changes what you see on the phone, not what runs there.

`mobile/common` (chan-mobile) is the shared runtime; `mobile/ios` (chan-ios) and `mobile/android` (chan-android) adapt it to each platform. The detailed contracts are in the system design's [web apps and desktop shell](../design.md#the-web-apps-and-the-desktop-shell).

## One WebView

Where the desktop opens a native window per chan window, a phone has one WebView, `main`, showing one page at a time: the launcher's Computers screen or one remote window. Opening a window navigates `main` to it, returning to Computers clears that page, and closing a remote window discards its record and returns to the launcher. Because every page shares the WebView, native code checks each navigation of `main` against a live allow-list, handing an off-list web link to the system opener or refusing it, and the launcher's native events go out only while the launcher is showing.

## Hardware keyboard shortcuts

`main` injects the shared `desktop/src-tauri/src/key_bridge.js` initialization script unconditionally at construction with `window.__CHAN_KEY_BRIDGE_MODE__ = 'mobile'` so hardware keyboards on iPadOS (`Cmd` chords) and Android (the off-macOS chord set) dispatch `chan:command` workspace events without invoking desktop-only Tauri IPC commands (`toggle_launcher_panel`, `open_devtools`, `open_new_window`, `request_app_quit`, zoom, or window hide). Reload stays on the page's `app.window.reload` path so mobile recovery runs before `reload_window`. Modal keyboard owners (`PaneTreeOverlay` and Hybrid Nav) set `data-chan-keyboard-owner` so the mobile key bridge yields while they hold input while still absorbing `Mod+Shift+H`. Closing the last empty pane via `app.tab.close` stays a no-op instead of discarding the remote workspace window (explicit `app.window.close` still closes). Native window hiding is gated on host hide capability (`hide_window_from_close_confirm`, absent on mobile).

## The local launcher

The app runs an embedded chan server on the phone's loopback, and the launcher is its page. It manages remote gateways and devservers and hosts nothing itself: it builds no workspace or terminal tenant, and its local workspace and window requests answer 403. The app proves it still owns its loopback listeners before the launcher first loads and at every return to the foreground, and replaces one it cannot prove on a fresh port.

## Why terminal sessions are remote

A chan session lives in the process that hosts it, not in the view. The app suspends its connections when it leaves the foreground, and the platform can end a suspended app, so a phone cannot be that host. Terminals and workspaces run on a devserver and the phone is one more viewer: a terminal keeps running while the phone sleeps, loses its network or closes the app, and when its view attaches again it replays what the host's scrollback ring still holds, with a count of anything older that fell out of the ring. A `cs tunnel` listener runs on the phone instead, so it lives only in the foreground ([On a phone](../crates/chan-revtunnel/design.md#on-a-phone)).

## Sleep and reconnect

Leaving the foreground suspends the gateway roster polls, each devserver's poll and, through a gateway, its window feed, the protected WireGuard transport and every `cs tunnel`. The launcher keeps the rows it last had, and a request that fails across the transition marks no devserver down. On return the app proves its listeners, reconciles WireGuard and wakes every poll and feed at once. When a remote page is open, foreground recovery and reconnect wait on that page's own WireGuard ingress (matched from the verified page origin without host DNS lookup) while warming healthy sibling routes in the background and targeting gateway recovery events strictly to the verified page origin.

The window feed of a devserver reached through a gateway also measures the link: replies to the app's pings set the launcher's connection face (healthy, slow, stalled or reconnecting). A ping that spans a device sleep, seen as a gap in the feed's own reports or a step of the wall clock, is not timed, so sleep never reads as a slow link. A dropped feed redials with a growing backoff, and one silent across redials marks its devserver unreachable. Reload window in a pane's menu runs the app's recovery first where the page has the native commands.

## What the platform decides

The shared runtime decides transport and trust: gateway and WireGuard policy, the IPC commands and which origins get them, sign-in settlement, the navigation allow-list and recovery. Each adapter supplies, behind one native interface, what only its platform can do: the WebView's proxy and cookies, the system sign-in session (`ASWebAuthenticationSession` or Chrome Custom Tabs), the credential store, lifecycle and Back, backup exclusion, cache clearing, the native view a `cs tunnel` page opens in, and the share sheet. The platforms also set limits: protected pages need the WebView proxy of iOS 17 or later, and Android loads plain http only from loopback.

## What the phone keeps

The shared runtime keeps saved gateways, direct devservers, shared devservers trusted with native commands, and app settings in one config file under the app's chan home, on both platforms. Gateway sign-in tokens and direct devserver tokens go to the platform credential store under separate accounts, and a start moves any direct token it finds in the config file into the store. A WireGuard private key the app generates for a gateway is an owner-only file kept out of backups. The desktop keeps its own records under its own rules ([State and ownership](../design.md#state-and-ownership)).
