# Android runs Tauri's init scripts twice on the loopback launcher

Status: shipped in v0.139.0: `MainActivity.onWebViewCreate` clears `webView.initScripts` when `isDocumentStartScriptEnabled` is true (`18668c47a`, merged at `221397da2`), verified on the Android API 35 emulator with 0 console errors and 1 `launcher.first_paint` on cold start and reload; closed at [v0.139.0](../../release/release-v0.139.0.md).

## What exists

Each cold start of the Android app logs "Cannot redefine property" for `postMessage`, `metadata`, `__TAURI_PATTERN__`, `path` and `__TAURI_EVENT_PLUGIN_INTERNALS__` (5 per launcher document start; the earlier 445 count came from repeated loads across one bench run). Read from the generated Wry code: document-start scripts are registered and also run again in `onPageStarted` for pages loaded over plain HTTP that are not intercepted (the loopback launcher), without checking the feature flag. The bench injects nothing. No functional effect has been seen: the second run throws after the first has set the properties.

## To do

Stop the second run (upstream in Wry, or a guard in Chan's own init), confirm the errors are gone on the bench, and check nothing relied on the second run.

## Landed

Landed on `main` at `221397da2` (change `18668c47a`). `MainActivity.onWebViewCreate` (`mobile/android/gen/android/app/src/main/java/app/chan/android/MainActivity.kt`) now clears `webView.initScripts` when `webView is RustWebView && webView.isDocumentStartScriptEnabled`, leaving the document-start registrations in place and keeping the `onPageStarted` fallback intact on older WebViews without `DOCUMENT_START_SCRIPT`. Verified on the headless Android API 35 emulator (WebView 124.0.6367.219): base `b9b291ada` logged 5 `Cannot redefine property` console errors (one per property) and 2 `launcher.first_paint` reports on cold start, while `18668c47a` logged 0 console errors and 1 `launcher.first_paint` on both cold start and reload, with CDP proving `window.__TAURI_INTERNALS__.invoke`, `metadata.currentWindow.label == "main"`, `window.__TAURI__.event.listen`, and a live `native_vocabulary` round-trip (20 commands).

Next: closed.
