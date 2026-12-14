// @vitest-environment node
//
// Build-time guard against re-introducing native browser dialogs.
//
// `window.alert`, `window.confirm`, and `window.prompt` fail silently
// in Chan.app's WKWebView and block the SPA in other browsers, so
// the codebase routes user prompts through the in-house ConfirmModal
// / PromptModal / uiPrompt / uiConfirm pair instead. This test scans
// every shipped source file under src, read from disk once
// (src/__tests__/shippedSources.ts), with the matcher the three apps
// share, which also catches a bare call and skips comments.

import { describe, expect, test } from "vitest";
import { nativeDialogCalls } from "../../web-shared/src/__tests__/nativeDialogs";
import { isTestSource, sources } from "./__tests__/shippedSources";

describe("no native browser dialogs in shipped sources", () => {
  // Source-text contract: no shipped module calls a native dialog, which fails silently in the desktop WebView.
  test("alert / confirm / prompt are not invoked, bare or on window", () => {
    const offences: string[] = [];
    for (const [rel, text] of Object.entries(sources)) {
      if (isTestSource(rel)) continue;
      offences.push(...nativeDialogCalls(rel, text));
    }
    expect(
      offences,
      `Native browser dialogs are forbidden in shipped sources. ` +
        `Use uiPrompt / uiConfirm (PromptModal / ConfirmModal) instead. ` +
        `Offending sites:\n  ${offences.join("\n  ")}`,
    ).toEqual([]);
  });
});
