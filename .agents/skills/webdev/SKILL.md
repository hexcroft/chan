---
name: webdev
description: >-
  Frontend and web app work, especially TypeScript, Svelte 5, Vite,
  SPA architecture, browser APIs, CodeMirror 6, and Rust-backed web frontends.
when_to_use: >-
  Building or reviewing the chan SPA (`web/`), the marketing site, or
  any browser/WebView surface; deciding shell vs feature boundaries, command and
  keyboard model, or Tauri host readiness.
---

# Web development

Use the [workspace design](../../../web/packages/workspace-app/src/design.md) and [system boundaries](../../../design.md). Keep the same SPA usable in a browser and a native WebView.

## Packages and checks

The `web/` npm workspace has six packages under `@chan/`.

- `workspace-app` builds the per-workspace SPA in `web/dist`. `launcher` builds Computers in `web-launcher/dist`. `profile` builds the gateway identity SPA. They share the client, keyboard model, command deck and chrome in `web-shared`.
- `ghostty-web-ng` exposes the terminal widget and VT binding. Use only its public API.
- `marketing` builds chan.app and the manual.

Run focused Vitest tests and the package's `npm run check` while iterating. The [frontend gate](../gate/SKILL.md#scoped-checks) is `make web-check` for the first five packages. It builds the launcher and workspace app, runs Svelte checks and Vitest on the four Svelte packages and runs tsc and Vitest on the widget (`vt/**/*.test.ts` and `lib/**/*.test.ts`). Run `make web-marketing-check` for the site's composite check including Svelte, Vitest, script syntax, production build and smokes.

## Browser and native boundaries

- Use Vite, Svelte 5, TypeScript, component CSS, `@chan/web-shared/theme.css` and `@lucide/svelte`. Keep `vite.config.ts` small. Prefer defaults and official plugins. Treat `index.html` as source. Keep assets in the pipeline except public root files. Lazy-load heavy surfaces with dynamic imports.
- Put native `fetch` behind a typed client. Share HTTP/WebSocket transport across hosts. Rust serves or embeds static builds. Dev proxies are local conveniences. Only expose `VITE_` variables to the frontend. Never include secrets.
- Localize host detection, platform labels and command events in the bridge. Keep invokes and globals in audited modules with ACL parity. Use in-app modals. Native `alert`, `confirm` and `prompt` can fail silently.
- Outside the strict widget boundary, reach a library internal only when its public API cannot express the operation. Isolate the access, detect support, fall back to public behavior and test the real locked library so an incompatible upgrade fails visibly.

## State and editor

- Use `$state`, typed `$props()` and `$derived` for computed values. Reserve `$bindable` for real two-way state such as inputs and widths. Use snippets for repeated render regions.
- Use `$effect` for DOM, subscriptions, timers, requests and imperative integrations. Return cleanup and avoid write loops. Share state through focused `.svelte.ts` modules or context with small domain APIs. Give commands, pane and overlay IDs, tabs and inspector targets explicit types. Split components at ownership boundaries.
- Keep one backing document in CodeMirror 6. Treat `EditorState` as immutable and dispatch transactions. Use facets and extensions instead of mutating the DOM. Keep dynamic language, theme, read-only, wrapping and keymap configuration in compartments. Order keymaps with explicit precedence.
- State fields track transactions. View plugins own shallow DOM integration and release it in `destroy`. Use decorations and widgets to present WYSIWYG over the source. Destroy each `EditorView` on unmount.

## Shell and commands

- `Pane.svelte` hosts tab bodies including files and graph. The shell manages splits, resize, active focus and restoration. `App.svelte` owns global overlays such as `SearchPanel` and global keyboard handling. Feature bodies own loading, content and actions and stay independent of modal placement.
- `OverlayShell` handles backdrop, stack, safe-area gutters, maximize/restore sizing and motion. Put maximize/restore left, context centered and actions/close right. Navigation can sit left. `Inspector` supplies resizable side chrome. Escape closes only the topmost overlay. Restore focus on dismissal.
- Share one action list between `HamburgerMenu` and the context menu. Preserve native input menus except where a dedicated editor menu replaces them. Portal fixed menus and popovers out of transformed ancestors.
- Bind platform chords to stable command IDs centrally. Dispatch the same behavior from keyboard, menus, context menus and the host bridge. Use web fallbacks for browser-reserved chords and native remapping where supported. Prefer `KeyboardEvent.code` when modifiers change `key`, especially macOS Option. Match visible labels and shortcut tables. `make shortcuts-check` checks generated `chan serve --help` parity.
- Use semantic controls, keyboard access, visible focus and ARIA where native semantics fall short. Keep control sizes stable and avoid text overlap. Check stacking, Escape, menu positioning and parity, dispatch, focus restoration, safe areas, mobile and small windows. Exercise reactive changes in the browser and affected native interactions in their WebViews.

## Tests

Prefer observable behavior. Call exports or use Svelte `mount`, mounting the whole app over `src/demo/` for cross-component behavior. Assert DOM, public state, actual requests or returns. Tests should survive comment and spelling changes.

- Source assertions (`?raw`, raw globs or filesystem reads) require a build-time invariant with no behavioral seam. Read the [source-test exception ledger](references/source-test-exceptions.md) when changing these tests. Update it **in the same commit** as a new or changed exception and put a one-line contract comment above each surviving pin. Replace source checks once behavior covers the contract.
- Never assert comment text or vacuous absence. Use a negative only for a plausible regression that a positive cannot express. Prove scanners read the intended modules and catch planted failures.
- Colocate `<module>[.<concern>].test.ts` with the module. Use domain names. Commit a pure rename before editing a moved test. Keep shared fixtures in the package's `src/__tests__/` outside production scans and avoid `*.test.ts` names for fixtures.
