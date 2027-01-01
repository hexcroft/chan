# Frontend source-test exceptions

Apply the [test policy](../SKILL.md#tests) first. Update this ledger in the same commit as the pin and state its contract in a one-line comment at the assertion. A reader listed here does not authorize similar checks. Paths start at `web/packages/workspace-app/src/` unless a package is named.

## Build and cross-language contracts

- `no_native_dialogs.test.ts` in workspace-app, launcher and profile scans every shipped module, including future modules, for bare and `window.`, `globalThis.` or `self.` calls to `alert`, `confirm` and `prompt`. A mounted path cannot prove WebView safety tree-wide.
- `random_uuid_centralization.test.ts` restricts `crypto.randomUUID`, which can fail on plain HTTP, to `state/ids.ts` and exactly the fallback owners in `OWN_MINT`. Fail on new sites and stale exceptions after adoption of `newUuid`.
- `tauri_invoke_centralization.test.ts` limits `tauriInvoke` to `api/desktop.ts` and Tauri globals to the audited modules Rust reads with `include_str!` for ACL parity.
- `editor/widgets/widgetWritable.test.ts` requires every widget dispatching document changes to import the write predicate. Future widgets enter the scan automatically.
- `components/TerminalTab.freshShellModes.test.ts` compares fresh-shell resets with the full tracked mode set in `crates/chan-library/src/terminal_sessions.rs`. A new server mode must also clear in the client.
- `components/settings/settingsDocInventory.test.ts` matches `docs/config-reference.md` preference tables against `CONFIG_KEYS` in `crates/chan/src/config.rs`. Collections alone are read-only to `chan config set`. Settings paths must name a section on the rail.
- `state/menubarChords.test.ts` checks native Rust menu IDs, labels and accelerators in `desktop/src-tauri/src/main.rs` against visible macOS chord data. Vitest cannot instantiate the native menu. Prefer shared data if the builder becomes data-driven.

### Widget boundaries

- `ghostty_old_format.test.ts` scans the app's TypeScript and Svelte files for the legacy loader, root wasm, cell representation, flags, renderer inputs and readers. `web/packages/ghostty-web-ng/vt/oldCellFormat.test.ts` covers the widget's `lib/` implementation, `vt/` sources and tests, and `package.json`. Check representative terminal modules are present. Remove a negative if the boundary no longer admits that regression.
- `ghostty_widget_boundary.test.ts` checks all app modules, including Svelte scripts and markup expressions, with TypeScript and the Svelte parser. Inspect its header for known gaps. Require planted modules proving each rule on every run. Runtime fallback can conceal private reads after upgrades.
- Disallow imports past the export map including relative links, templates and resolved paths. Disallow private or type-only invented members, including through subclasses, interfaces, intersections and constrained type parameters. Preserve real subclass members and `#private` state.
- Disallow patching instances through writes, assignment, property definition, freeze, seal, preventExtensions or Reflect variants. In shipped code reject prototype access, impossible casts, casts hiding widget members, implementation-member names, structural substitutes exposing internals and escapes to uninformative types (`any`, `unknown`, `object` or `{}`), including callbacks and descriptor inspection.

## Layout, theme and paint

jsdom can apply injected styles. It cannot reproduce layout, real pointer behavior or WebView painting. Component CSS can also be missing from the test transform. Pin only the invariant that the behavioral test cannot see.

### Launcher

- `themeTokens.test.ts` compares both token sets and rejects literal copies of token colors. Resolved colors hide token provenance.
- `buttonStyles.test.ts` resolves specificity and source order across the sheet and compiled rules. Top-bar toggles retain hover tint and icon, update and confirm buttons inherit `.icon-btn` or `.btn` sizing without overrides. A DOM click cannot show pointer styling.
- `components/AddCard.layout.test.ts` checks `min-height: 0` on flip wrappers so the card scrolls tall forms, and `overflow: clip` on the stage so focus cannot scroll it offscreen.
- `components/Carousel.scroll.test.ts` pairs bottom padding with end scroll padding. Wheel range and keyboard `scrollIntoView` must leave the same margin below the final row.
- `LauncherDemo.test.ts` checks a size container and `100cqh` deck height so the carousel follows its frame independently of viewport height.
- Launcher `lib/flip.test.ts` and workspace `components/Pane.test.ts` check visibility at rest, handover at the easing curve's 90-degree crossing, reduced motion and unambiguous `animationend` keyframe matching. WebKitGTK can ignore `backface-visibility`. Verify [native rendering](../../../../scripts/e2e/scenarios/desktop-webview-rendering.md).

### Workspace

- `components/DashboardTab.keepAlive.test.ts` and `components/FileEditorTab.keepAlive.test.ts` require full-box absolute positioning, zero inset and hidden visibility to retain index graph and CodeMirror geometry. `components/GraphPanel.keepAlive.test.ts` keeps a hidden canvas sized to preserve pan and zoom. `display: none` would collapse them.
- `components/Pane.stripAutoHide.test.ts` observes the class on a mounted strip and checks that the rule actually removes it from layout. Prefer measured space in a browser.
- `components/Pane.surfaceTheme.test.ts` checks that App theme rules reach any `[data-theme]` subtree. `editor/JsonNode.colors.test.ts` requires string, number and boolean tokens defined by both themes without a local theme override. The presence of an attribute alone cannot establish inheritance.
- `App.motionToken.test.ts` checks one root `--ease-pop` definition and all easing references across Svelte and CSS outside fixtures. A rendered curve cannot distinguish a pasted value.
- `components/dragFocusColour.test.ts` checks the four root/pane presets, `data-focus-color` and the window focus expression across tab drag, insertion, split and drop markers, pane outlines, targets, previews and resize handles. Reject fixed colors and check hover wins over idle invisibility and floating bar keyboard focus. Browser smoke `176-drag-focus-colour` checks paint.
- `state/graphPalette.test.ts` matches literal CSS blocks in App and GraphTuner to TypeScript defaults. `components/WorkspaceInfoBody.test.ts` compares compiled meta-grid column rules with the code report across workspace, file, language and tag inspectors. Matching `max-content` tracks keep values aligned.
- `state/keyboardOwner.paint.test.ts` checks CSS stacking against keyboard priority. Window covers sit above window surveys and dialogs. The close prompt sits above reconnect/session-ended covers and below other covers. The survey sits above dialogs and command deck. Dialogs beat overlays, which beat a terminal survey. The command deck uses the host's layer.
- `components/DisconnectOverlay.recovery.test.ts` checks no outline on the cover, retained button focus rings and a `rgba(0, 0, 0, 0.62)` scrim without backdrop blur. Re-blurring each spinner frame burdens the WebView.
- `components/TerminalConnectionNotice.test.ts` checks the absolute, capped natural-width pill, card background, border, no inset or animation and stable absolute live region outside layout.
- `components/terminalHostCaret.test.ts` requires a transparent caret on the contenteditable terminal host because the terminal paints its own cursor.
- `components/TerminalTab.font.test.ts` checks boot import of `fonts.css`, relative `@font-face` source under tenant prefixes and family parity with the terminal. The font and `OFL.txt` are assets.
- `editor/wysiwygLayerOrder.test.ts` checks negative-z paint layers so selections stay above page fill. `editor/decorations/blocks.test.ts` pairs decorated lines with CSS consumers of each `--cm-md-*` variable, including `--cm-md-list-level` on `cm-md-list-hang` for nested indentation.
- `editor/widgets/table.test.ts` checks shrinkable content and horizontal scrolling with inline-size containment on `cm-md-table-wrap`. Keep table, diagram, edited image and page-break block roots free of vertical margins. CodeMirror omits margins from its height map and clicks below a widget can resolve to the wrong line.
- `editor/ExcalidrawCanvas.test.ts` requires `display: none` on the offscreen shell because WKWebView can leak a visibility-hidden island. The island imports Excalidraw CSS so its chunk carries styles even when Vitest drops imports.

### Behavior to cover directly

`terminal/mobileKeyboard.test.ts` reads the literal `App.svelte` startup call for the shared touch-host keyboard watcher. This is a spelling check, outside the build-time exception rule. Replace it with a mounted touch boot and teardown assertion when changing that test. Exercise initial viewport measurements and multiple followers.

## Readers outside the exception rule

Styles injected to exercise mounted behavior are test inputs. Examples include launcher `components/Gateways.test.ts` and workspace `components/FileBrowserSurface.theme.test.ts`, `components/Pane.accessibility.test.ts` and `components/DisconnectOverlay.computers.test.ts`. In `components/WorkspaceInfoBody.test.ts` distinguish injected styles from the direct compiled-rule comparison above.

Shipped assets, shared fixtures and scripts executed as shipped are also inputs. Keep these checks behavioral.

- `graph/workspaceSearchParity.test.ts` uses JSON fixtures. `aboutLinks.test.ts` and `graph/sharedGraph.test.ts` also read assets or fixtures.
- `terminal/coreScreenModes.test.ts` runs vendored wasm. `CHAN_RECORD_CORE_MODES=1` records streams and readings in `crates/chan-library/tests/fixtures/core-screen-modes.json` using the vendor README Tag. The widget package's `vt/ghosttyVt.vendored.test.ts` checks the core hash, size, version, optimize mode and minisign signature against the README and detached signature.
- `state/replica/pump.lineHunks.test.ts` and `state/replica/lines.hunks.test.ts` use `fixtures/line-hunks/mapping.json` for server `synthetic_changes` over named and generated pairs, whole-line fallback, live pump updates and `lineChange` boundaries. Rust `line_hunk_mapping_fixture_is_current` verifies it and `CHAN_RECORD_LINE_HUNKS=1` regenerates it.
- `state/replica/replica.schedules.test.ts` drives `fixtures/doc-schedules/schedules.json` shared with server document sessions. `state/tabDocs.coldBudget.test.ts` checks `TEXT_WRITE_LIMIT_BYTES` for unloaded hubs against `fixtures/text-limits/limits.json` from `TEXT_WRITE_LIMIT`.
- `state/desktopBridgeLayout.test.ts` runs `key_bridge.js`, `launcher_bridge.js` and the connecting page over shared `shortcutKey` vectors. `state/keyboardLayout.test.ts` checks layout letters and `state/shortcuts.inspector.test.ts` checks displayed inspector chords through the actual key bridge.
- `state/extensionRelayLayout.test.ts` runs the script blocks in `crates/chan-server/examples/echo-extension.html` to verify relay parity with accepted keydowns.
