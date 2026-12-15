// @vitest-environment jsdom
//
// Mounted regression tests for mobile workspace chords over the real
// api/desktop.ts IPC helpers and a recorded window.__TAURI__.core.invoke bridge:
// - Closing an empty single pane via app.tab.close (Cmd+W on iPadOS,
//   Ctrl+Shift+W on Android) must stay a no-op on mobile while explicit
//   app.window.close still closes the window and desktop empty-pane close is
//   unchanged.
// - Hide window (app.window.hide) must stay unavailable and emit zero
//   hide_window_from_close_confirm IPC on mobile even with a custom shortcut
//   override or direct helper call, while desktop keeps hide working.

import { readFileSync } from "node:fs";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { hideWindowFromCloseConfirm } from "./api/desktop";
import { resetHostVocabularyForTests } from "./api/nativeVocabulary";
import { hostCommand, mountApp, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { fileTab, resetLayout } from "./__tests__/tabs";
import { allCommands, commandContext } from "./state/commands";
import { assignOverride, hydrateOverrides } from "./state/keymapOverrides.svelte";
import {
  __testResetSessionDiscarded,
  __testResetSessionWrites,
  __testSetSessionLoad,
  clearRemoteApplyEmptyWindow,
} from "./state/store.svelte";
import { __resetWindowLifecycle } from "./state/windowLifecycle.svelte";

stubAppEnvironment();

const KEY_BRIDGE = readFileSync("../../../desktop/src-tauri/src/key_bridge.js", "utf8");
const MAC_DESKTOP_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const IPAD_DESKTOP_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
const ANDROID_UA =
  "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Mobile Safari/537.36";

function dispatchKey(target: EventTarget, init: KeyboardEventInit): KeyboardEvent {
  const event = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...init });
  target.dispatchEvent(event);
  return event;
}

async function drain(turns = 8): Promise<void> {
  for (let i = 0; i < turns; i += 1) await settle();
}

describe("mobile workspace chords over real desktop IPC wrappers", () => {
  const installedListeners: Array<[string, EventListenerOrEventListenerObject, boolean]> = [];
  const invokedIpc: string[] = [];
  let hadTauri = false;
  let prevTauri: unknown;
  let hadInternals = false;
  let prevInternals: unknown;

  function setupHost(opts: {
    userAgent: string;
    label: string;
    mobileBridge: boolean;
  }): void {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(opts.userAgent);
    const win = window as unknown as Record<string, unknown>;
    hadTauri = "__TAURI__" in win;
    prevTauri = win.__TAURI__;
    hadInternals = "__TAURI_INTERNALS__" in win;
    prevInternals = win.__TAURI_INTERNALS__;
    win.__TAURI__ = {
      core: {
        invoke: (cmd: string) => {
          invokedIpc.push(cmd);
          return Promise.resolve(null);
        },
      },
    };
    win.__TAURI_INTERNALS__ = {
      metadata: {
        currentWindow: { label: opts.label },
        currentWebview: { label: opts.label },
      },
    };
    if (opts.mobileBridge) {
      const origAdd = window.addEventListener.bind(window);
      const addSpy = vi.spyOn(window, "addEventListener").mockImplementation(
        (
          type: string,
          listener: EventListenerOrEventListenerObject,
          options?: boolean | AddEventListenerOptions,
        ) => {
          const capture = typeof options === "boolean" ? options : Boolean(options?.capture);
          installedListeners.push([type, listener, capture]);
          origAdd(type, listener, options);
        },
      );
      try {
        const mobileScript = `window.__CHAN_KEY_BRIDGE_MODE__ = 'mobile';\n${KEY_BRIDGE}`;
        new Function("window", "location", "CustomEvent", "navigator", mobileScript)(
          window,
          { pathname: "/" },
          CustomEvent,
          { userAgent: opts.userAgent },
        );
      } finally {
        addSpy.mockRestore();
      }
      expect(installedListeners).toHaveLength(1);
    }
  }

  beforeEach(() => {
    invokedIpc.splice(0);
    resetHostVocabularyForTests();
    hydrateOverrides(null);
    __testResetSessionDiscarded();
    __testResetSessionWrites();
    __testSetSessionLoad(false);
  });

  afterEach(async () => {
    hydrateOverrides(null);
    resetHostVocabularyForTests();
    __resetWindowLifecycle();
    await unmountApp();
    clearRemoteApplyEmptyWindow();
    __testResetSessionDiscarded();
    __testResetSessionWrites();
    for (const [type, listener, capture] of installedListeners.splice(0)) {
      window.removeEventListener(type, listener, capture);
    }
    const win = window as unknown as Record<string, unknown>;
    delete win.__CHAN_KEY_BRIDGE__;
    delete win.__CHAN_KEY_BRIDGE_MODE__;
    if (hadTauri) {
      win.__TAURI__ = prevTauri;
    } else {
      delete win.__TAURI__;
    }
    if (hadInternals) {
      win.__TAURI_INTERNALS__ = prevInternals;
    } else {
      delete win.__TAURI_INTERNALS__;
    }
    vi.restoreAllMocks();
  });

  describe("empty single-pane tab close", () => {
    test("iPadOS: Cmd+W on an empty single pane emits zero close IPC while explicit app.window.close still closes", async () => {
      setupHost({ userAgent: IPAD_DESKTOP_UA, label: "main", mobileBridge: true });
      await mountApp();
      resetLayout([]);
      await settle();
      invokedIpc.splice(0);

      dispatchKey(document.body, { key: "w", code: "KeyW", metaKey: true });
      await drain();

      expect(
        invokedIpc.filter((cmd) => cmd === "close_window_refusal" || cmd === "request_close_window"),
        "Cmd+W on an empty mobile pane must not trigger window close IPC",
      ).toEqual([]);

      invokedIpc.splice(0);
      hostCommand("app.window.close");
      await vi.waitFor(() => expect(invokedIpc).toContain("request_close_window"));
    });

    test("Android: Ctrl+Shift+W on an empty single pane emits zero close IPC", async () => {
      setupHost({ userAgent: ANDROID_UA, label: "main", mobileBridge: true });
      await mountApp();
      resetLayout([]);
      await settle();
      invokedIpc.splice(0);

      dispatchKey(document.body, { key: "W", code: "KeyW", ctrlKey: true, shiftKey: true });
      await drain();

      expect(
        invokedIpc.filter((cmd) => cmd === "close_window_refusal" || cmd === "request_close_window"),
        "Ctrl+Shift+W on an empty mobile pane must not trigger window close IPC",
      ).toEqual([]);
    });

    test("desktop control: app.tab.close on an empty single pane still checks refusal and closes the window", async () => {
      setupHost({ userAgent: MAC_DESKTOP_UA, label: "local::test", mobileBridge: false });
      await mountApp();
      resetLayout([]);
      await settle();
      invokedIpc.splice(0);

      hostCommand("app.tab.close");
      await vi.waitFor(() => expect(invokedIpc).toContain("request_close_window"));

      expect(invokedIpc).toContain("close_window_refusal");
      expect(invokedIpc).toContain("request_close_window");
    });
  });

  describe("Hide window command and custom shortcut override", () => {
    test.each<[string, string, KeyboardEventInit]>([
      ["iPadOS", IPAD_DESKTOP_UA, { key: "j", code: "KeyJ", metaKey: true }],
      ["Android", ANDROID_UA, { key: "j", code: "KeyJ", ctrlKey: true }],
    ])("%s: custom Mod+J override, command availability, and direct helper invoke zero hide IPC", async (_label, ua, chord) => {
      setupHost({ userAgent: ua, label: "main", mobileBridge: true });
      await mountApp();
      resetLayout([fileTab({ id: "tab-a", path: "README.md", content: "hello", saved: "hello" })]);
      await settle();

      assignOverride("app.window.hide", "Mod+J");
      invokedIpc.splice(0);

      dispatchKey(document.body, chord);
      await drain();

      expect(
        invokedIpc.filter((cmd) => cmd === "hide_window_from_close_confirm"),
        "custom Hide window chord must not fire hide IPC on mobile",
      ).toEqual([]);

      const hide = allCommands().find((command) => command.id === "app.window.hide");
      expect(hide).toBeDefined();
      expect(hide!.available(commandContext())).toBe(false);
      expect(hide!.unavailableReason?.(commandContext())).toBe("Needs the desktop app");

      const direct = await hideWindowFromCloseConfirm();
      expect(direct).toBeNull();
      expect(invokedIpc.filter((cmd) => cmd === "hide_window_from_close_confirm")).toEqual([]);
    });

    test("desktop control: custom Mod+J override on Hide window invokes hide_window_from_close_confirm", async () => {
      setupHost({ userAgent: MAC_DESKTOP_UA, label: "local::test", mobileBridge: false });
      await mountApp();
      resetLayout([fileTab({ id: "tab-a", path: "README.md", content: "hello", saved: "hello" })]);
      await settle();

      assignOverride("app.window.hide", "Mod+J");
      invokedIpc.splice(0);

      dispatchKey(document.body, { key: "j", code: "KeyJ", metaKey: true });
      await vi.waitFor(() => expect(invokedIpc).toContain("hide_window_from_close_confirm"));
    });
  });
});
