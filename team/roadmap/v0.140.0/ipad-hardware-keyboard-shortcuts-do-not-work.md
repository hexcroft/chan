# Hardware keyboard shortcuts do not work in the iPad app

Status: built on `main` (merge `5e020810c`); awaiting real-iPad hardware keyboard reading (Acceptance 3). Accepted for v0.140.0 by the owner on 2026-12-15 ("there's one thing I'd like to sort out first, which is the ability to use chan on an ipad with a keyboard - it's my own case, and today I realised I cannot use the common macOS cmd+/ for example to split pane, and so on").

## What is there now

Read on `main` at `c1bfe280e`.

- In `mobile/common/src/boot.rs:246-286`, the single `"main"` webview runs under Tauri (which injects `window.__TAURI_INTERNALS__`) and registers only `LAUNCHER_FIRST_PAINT_SCRIPT` (behind `#[cfg(feature = "diagnostic-log")]`), with no keyboard-bridge init script.
- Because `window.__TAURI_INTERNALS__` is present and iPadOS reports `Mac OS X` or `Macintosh` in `navigator.userAgent`, `web/packages/workspace-app/src/state/shortcuts.ts` resolves `currentPlatform() === "native"` (`shortcuts.ts:981-986`) and `currentOS() === "mac"` (`shortcuts.ts:639-645`). The workspace SPA therefore displays and expects macOS desktop chords: `Cmd+/` (split right), `Cmd+Shift+/` (split down), `Cmd+[` / `Cmd+]` (previous/next pane), `Cmd+Shift+[` / `Cmd+Shift+]` (previous/next tab), `Cmd+1..9` (jump to tab), `Cmd+T` (new terminal), `Cmd+Shift+T` (reopen closed tab), `Cmd+F` / `Cmd+G` / `Cmd+Shift+G` (find/next/prev), `Cmd+W` (close tab), `Cmd+R` (reload), `Cmd+K` (command launcher), `Cmd+.` (Hybrid Nav), `Cmd+,` (settings), `Cmd+Shift+A` (pane tree), `Cmd+Shift+P` (Rich Prompt), and `Cmd+Shift+S` (search).
- In `web/packages/workspace-app/src/App.svelte:1209-1365`, `Cmd+/`, `Cmd+Shift+/`, `Cmd+[`, `Cmd+]`, `Cmd+Shift+[`, `Cmd+Shift+]`, `Cmd+1..9`, `Cmd+T`, `Cmd+Shift+T`, `Cmd+F`, `Cmd+G`, and `Cmd+Shift+G` are not handled in the SPA's own `onWindowKey`: they rely on `chan-desktop`'s `desktop/src-tauri/src/key_bridge.js` (injected in `desktop/src-tauri/src/serve.rs:1226`) to intercept the keydown in capture phase and dispatch `chan:command`. Because `mobile/common/src/boot.rs` injects no key bridge, every bridge-owned chord is dead in the native iPad app.
- `desktop/src-tauri/src/key_bridge.js` cannot be injected verbatim into `mobile/common`: desktop-only Tauri IPC commands (`open_devtools`, `request_app_quit`, `zoom_in`, `zoom_out`, `zoom_reset`, and `hide_window_from_close_confirm`) do not exist in the single-webview mobile runtime (`mobile/common`, while `reload_window`, `toggle_launcher_panel`, `open_new_window`, and `request_close_window` are registered for page/launcher actions), and desktop-only window chords (`Cmd+Shift+W` close window, `Cmd+Shift+H` hide window) do not apply to single-webview mobile.
- On real iPadOS `WKWebView` with an external hardware keyboard, UIKit's `UIResponder` chain or `WKWebView` default `UIKeyCommand` handling may also claim specific `Cmd+` chords (such as `Cmd+F`, `Cmd+W`, `Cmd+R`) before DOM `keydown` fires; that has not been measured on iPadOS yet.

## Decided, 2026-12-15

- Scope is the native Chan iPad/iOS app (`chan-ios` over `mobile/common`), not iPad Safari ("ipad only, not ipad safari"). Plain mobile browsers keep the web chord set unchanged.

## Desired contract

In the native Chan app on iPad with a hardware keyboard, macOS workspace chords work reliably across editor, terminal, and empty panes without invoking missing desktop IPC commands.

- **SPA chords work through a shared bridge.** `Cmd+/` (split right), `Cmd+Shift+/` (split down), `Cmd+[` / `Cmd+]` (previous/next pane), `Cmd+Shift+[` / `Cmd+Shift+]` (previous/next tab), `Cmd+1..9` (jump to tab), `Cmd+T` (new terminal), `Cmd+Shift+T` (reopen closed tab), `Cmd+W` (close tab), `Cmd+F` / `Cmd+G` / `Cmd+Shift+G` (find, respecting `terminalHasFocus()` so `Cmd+F` reaches a focused terminal's own find bar), `Cmd+K` (command launcher), `Cmd+.` (Hybrid Nav), `Cmd+,` (settings), `Cmd+Shift+A` (pane tree), `Cmd+Shift+P` (Rich Prompt), `Cmd+Shift+S` (search), and `Cmd+R` (in-page reload) work across focused editors, focused terminals, and empty panes.
- **No direct IPC from the mobile bridge.** The mobile bridge dispatches only SPA `chan:command` events and invokes zero Tauri IPC commands directly (leaving desktop-only IPC chords untouched and routing `Cmd+R` / `Ctrl+Shift+R` through `app.window.reload` so the SPA's `reloadWindow()` runs pre-recovery flush, `mobile_recover_connection`, and mobile-registered `reload_window`; behind a full-window cover `Cmd+R` stays inactive on mobile because the cover provides Reload). Single-webview mobile semantics are explicit for `Cmd+Shift+W` / `Ctrl+Alt+W` (no-op), `Mod+Shift+H` (absorbed with Hide gated on host capability), and closing the last empty pane via `Cmd+W` (no-op rather than discarding the remote window).
- **Single source of truth for chord resolution.** Share layout/symbol resolution (including non-US layouts, shifted punctuation, and IME/composition guards) with `desktop/src-tauri/src/key_bridge.js` and verify both desktop and mobile modes against the shared `desktopBridgeLayout.test.ts` vectors. Android hardware keyboards inherit the corresponding off-mac SPA subset through the same mobile bridge.
- **UIKit / WKWebView delivery verified on iPadOS.** Confirm on an iPadOS simulator (and owner's real iPad) whether `WKWebView` delivers every required `Cmd+` chord to DOM `keydown`; where UIKit intercepts a chord before WebKit, add the minimal `mobile/ios` responder/key-command hook needed so it reaches the page cleanly without breaking iPadOS system shortcuts (`Cmd+Tab`, `Cmd+Space`, `Cmd+H`).

## Implementation boundaries

- `mobile/common` (`boot.rs` init script injection), `mobile/ios` (only if iPadOS `WKWebView` intercepts any required `Cmd+` chord before DOM `keydown`), shared key-bridge JS (`desktop/src-tauri/src/key_bridge.js` factored or parameterized for mobile vs desktop so chord logic does not fork), and `web/packages/workspace-app` (`desktopBridgeLayout.test.ts` and any mobile-specific shortcut filtering needed so `make shortcuts-check` stays green).
- No changes to desktop shortcut bindings or iPad Safari web fallback bindings.

## Acceptance

1. Unit/bridge tests run the mobile bridge configuration against `desktopBridgeLayout.test.ts` layout vectors (US, Dvorak, QWERTZ, focused terminal vs editor) proving `Cmd+/`, `Cmd+Shift+/`, `Cmd+[/]`, `Cmd+Shift+[/]`, `Cmd+1..9`, `Cmd+T`, `Cmd+Shift+T`, `Cmd+W`, `Cmd+F/G/Shift+G` fire the exact `chan:command` events and zero desktop-only IPC commands are invoked.
2. `mobile/common` tests verify the init script is installed on `"main"` in release and debug builds (not gated behind `diagnostic-log`), and that `chan-desktop` bridge tests stay green.
3. iPadOS simulator reading (and owner real-iPad reading with hardware keyboard) confirms `Cmd+/`, `Cmd+Shift+/`, `Cmd+[/]`, `Cmd+T`, `Cmd+W`, `Cmd+1..9`, `Cmd+K`, and `Cmd+F` work in both a focused editor and a focused terminal.
4. `make shortcuts-check` and `make web-check` pass, and each bridge guard has a test shown red when removed.

## Built

- Merged `v0140/mobile-ipadkeys` at `5e020810c`: parameterized `desktop/src-tauri/src/key_bridge.js` via `window.__CHAN_KEY_BRIDGE_MODE__ = 'mobile'` (top-frame and idempotency guards, zero direct bridge IPC, `app.window.reload` routing, modal owner yield via `data-chan-keyboard-owner`, `Mod+Shift+H` absorption), chained unconditional `.initialization_script(MOBILE_KEY_BRIDGE_JS)` on `main` in `mobile/common/src/boot.rs`, gated empty-pane close and native Hide capability in `web/packages/workspace-app`, and pinned behind-tree Pane Tree chord handling (matching `App.svelte` cover exemptions; note that in a plain browser with focus programmatically left behind an open Pane Tree, behind-tree modified chords are also cancelled matching covers, while body and inside-tree defaults remain untouched).
- `mobile/ios` UIKit/responder hooks remain intentionally gated on real-iPad measurement (Acceptance 3): if real-iPad hardware keyboard testing finds any UIKit-intercepted chord, add the minimal public-API responder hook dispatching a synthetic `keydown` to the shared bridge.

Next: owner.
