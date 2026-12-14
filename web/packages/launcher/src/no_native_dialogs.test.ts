// Build-time guard against native browser dialogs.
//
// window.alert / window.confirm / window.prompt fail silently in chan's
// WKWebView and block the SPA elsewhere, so the launcher routes every prompt
// through the in-SPA Modal instead. This scans every shipped source via
// Vite's import.meta.glob (zero node-types footprint) with the matcher the
// three apps share, and fails if a call appears, bare or on window.

import { describe, expect, test } from "vitest";
import { nativeDialogCalls } from "../../web-shared/src/__tests__/nativeDialogs";

// import.meta.glob must be referenced by its full property path on a literal
// import.meta so Vite can rewrite it statically; the type isn't part of the
// standard ImportMeta declarations, so suppress the missing-prop check here.
const sources = (
  // @ts-expect-error import.meta.glob is a Vite-only static helper.
  import.meta.glob(["./**/*.ts", "./**/*.svelte"], {
    query: "?raw",
    import: "default",
    eager: true,
  })
) as Record<string, string>;

function isShipped(rel: string): boolean {
  return !/\.test\.[mc]?[tj]sx?$/.test(rel);
}

describe("no native browser dialogs in shipped sources", () => {
  // Source-text contract: no shipped module calls a native dialog, which fails silently in the desktop WebView.
  test("alert / confirm / prompt are not invoked, bare or on window", () => {
    const offences: string[] = [];
    for (const [rel, text] of Object.entries(sources)) {
      if (!isShipped(rel)) continue;
      offences.push(...nativeDialogCalls(rel, text));
    }
    expect(offences, `Native dialogs are forbidden; use the in-SPA Modal.`).toEqual([]);
  });
});
