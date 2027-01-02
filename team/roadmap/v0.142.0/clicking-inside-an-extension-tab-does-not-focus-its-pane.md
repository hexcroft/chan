# Clicking inside an extension tab does not focus its pane

Status: accepted for v0.142.0 by the owner on 2027-01-02; not started.

## What is there now

Raised by the owner on 2027-01-02 while using split panes with `chan-ext-autobus`: when an extension tab is shown in one of the split panes, clicking anywhere inside the extension's body interacts with the extension as expected, but does not move pane focus (`layout.activePaneId`) to that pane the way clicking inside a terminal, editor, file browser, graph, or dashboard tab does.

At `4281434c3`:

- **Pane focus relies on parent-document `mousedown` events.** `Pane.svelte` calls `setActivePane(pane.id)` from its `onmousedown` handler on `.pane[data-pane-id]` ([Pane.svelte](../../../web/packages/workspace-app/src/components/Pane.svelte#L1548-L1557)), and `App.svelte` mirrors that with a capture-phase `window` `mousedown` listener for the first click after an OS window focus restore ([App.svelte](../../../web/packages/workspace-app/src/App.svelte#L2020-L2035)).
- **Extension tabs render inside an opaque sandboxed `<iframe>`.** `ExtensionTab.svelte` renders the extension body as `<iframe sandbox="allow-forms allow-scripts" ...>` ([ExtensionTab.svelte](../../../web/packages/workspace-app/src/components/ExtensionTab.svelte#L354-L361)), deliberately omitting `allow-same-origin` so extension scripts cannot read the parent DOM, storage, or bearer token ([docs/extensions.md](../../../docs/extensions.md#L18)).
- **Iframe pointer events never bubble to the parent document.** A click inside the extension iframe is handled solely by the child document, so neither `Pane.svelte`'s `onmousedown` nor `App.svelte`'s `window` `mousedown` fires. Clicking the extension's tab title in the tab strip still focuses the pane only because the strip sits in the parent document, and when `pane_strip_auto_hide` hides the strip on a single-tab pane there is no visible parent chrome left in that pane to click.
- **Wrong-pane side effects.** Because `layout.activePaneId` stays on the previously focused pane, the focus border/color remains on the wrong pane, `commandContext()` reports the wrong pane, and host shell chords relayed via `chan:extension-keydown:v2` ([ExtensionTab.svelte](../../../web/packages/workspace-app/src/components/ExtensionTab.svelte#L210-L214), [extensionBridge.ts](../../../web/packages/workspace-app/src/state/extensionBridge.ts#L10-L15)) dispatch directly onto `document` while the other pane is still active (so pressing `Cmd+W` / close-tab after clicking into an extension pane closes a tab in the previously active pane instead).

## Desired contract

- **Single-click pane activation without swallowing clicks.** Left-clicking or tapping anywhere inside an active extension tab in an unfocused split pane moves `layout.activePaneId` to that pane (`setActivePane(paneId)`) AND delivers the gesture to the extension on that first click (never blocking the first click behind a pointer-eating overlay).
- **Sandbox boundary preserved.** The iframe keeps `sandbox="allow-forms allow-scripts"` without `allow-same-origin`.
- **All cross-pane transitions covered.** Pane focus moves to the extension's pane when clicking into it from any parent-DOM pane (terminal, editor, file browser, graph, dashboard), when clicking directly from one extension iframe into another extension iframe in a different pane, and when clicking directly into an unfocused extension pane from an unfocused OS window.
- **No spurious focus steals.** Switching away from chan to another OS app (`Cmd+Tab` / blurring the window while `document.activeElement` has not newly moved to another pane's iframe) must not change `layout.activePaneId`. Respect `paneMode.stale` (matching [Pane.svelte](../../../web/packages/workspace-app/src/components/Pane.svelte#L1549)) and preserve the existing right-press focus rule (`button === 2` leaves focus in place, [workspace-app/src/design.md](../../../web/packages/workspace-app/src/design.md#L156)).
- **Relayed shell chords target the sending extension's pane.** Before `ExtensionTab.svelte` re-dispatches an allowlisted `chan:extension-keydown:v2` event onto `document`, ensure its own `paneId` is active (unless `paneMode.stale`) so a relayed chord never acts on another pane.

## Implementation boundaries

- Frontend and extension bridge only (`web/packages/workspace-app/src/components/ExtensionTab.svelte`, `web/packages/workspace-app/src/state/extensionBridge.ts`, `web/packages/workspace-app/src/components/Pane.svelte`, `web/packages/workspace-app/src/App.svelte`, `docs/extensions.md`, and the in-tree extension fixture); no server change.
- **Zero-cooperation baseline + optional bridge message:**
  1. Parent-side focus tracking (works for every extension, including extensions that do not opt into any bridge update): observe when `document.activeElement` newly becomes an extension tab's `frame` (e.g., on `window` `blur`/`focus` and `focusin` transitions) while `active && !presenting && !paneMode.stale`, and call `setActivePane(paneId)`. Track the previously observed `activeElement` so blurring the OS window away from an already-focused iframe does not mis-trigger.
  2. Optional narrow bridge message (`chan:extension-focus:v1` or primary-button `pointerdown`/`focusin` relay, strictly validated on `event.source === frame?.contentWindow`, ignoring `button === 2`): covers direct iframe-A to iframe-B clicks (where parent `window` does not reliably fire a second `blur` across Chromium and WebKit), clicks on non-focusable pixels inside the extension, and unfocused-OS-window clicks directly onto an inactive extension pane. Document it beside `chan:extension-keydown:v2` in `docs/extensions.md` and add it to the in-tree extension fixture (and `chan-ext-*` frontends).
- Measure real iframe focus/blur event sequences on both Chromium (WebView2 / Chrome) and WebKit (WKWebView / WebKitGTK) before finalizing the parent listener set, because WebKit and Chromium differ on parent `blur`/`activeElement` timing when switching directly between two cross-origin iframes.

## Acceptance

1. With a split layout containing a terminal (or editor) pane and an extension pane (`activePaneId` on the terminal), left-clicking inside the extension iframe moves `activePaneId` and the pane focus ring to the extension pane on the first click while still delivering the click to the extension UI, even when `pane_strip_auto_hide` hides the tab strip.
2. With two split panes each showing an extension tab, clicking directly from extension A's body into extension B's body moves `activePaneId` from A's pane to B's pane on the first click.
3. Clicking directly into an inactive extension pane while the OS window is unfocused moves `activePaneId` to that extension's pane; switching away via `Cmd+Tab` / OS blur without clicking another pane leaves `activePaneId` unchanged.
4. A right-click (`button === 2`) or a click while `paneMode.stale` is true does not steal `activePaneId`.
5. Pressing a relayed host chord (`chan:extension-keydown:v2`, e.g., `Cmd+W` or split/flip) inside an extension tab targets that extension's pane, never a previously active sibling pane.
6. The extension iframe keeps `sandbox="allow-forms allow-scripts"` (no `allow-same-origin`), and both unit tests (Vitest) and real browser checks (Chromium and WebKit) fail red without the fix and pass green with it.
