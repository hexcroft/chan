// @vitest-environment jsdom
//
// Mounted regression tests for mobile workspace chords over the real
// api/desktop.ts IPC helpers and a recorded window.__TAURI__.core.invoke bridge:
// - Closing an empty single pane via app.tab.close (Cmd+W on iPadOS,
//   Ctrl+Shift+W on Android) must stay a no-op on mobile while explicit
//   app.window.close still closes the window on an app the page read as
//   older than the close preflight, is refused with a status line on an app
//   whose vocabulary it could not read, and desktop empty-pane close is
//   unchanged.
// - Hide window (app.window.hide) must stay unavailable and emit zero
//   hide_window_from_close_confirm IPC on mobile even with a custom shortcut
//   override or direct helper call, while desktop keeps hide working.

import { readFileSync } from "node:fs";
import { afterEach, beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";

import { canHideNativeWindow, hideWindowFromCloseConfirm, isTauriMobileShell } from "./api/desktop";
import { hostVocabulary, resetHostVocabularyForTests } from "./api/nativeVocabulary";
import { hostCommand, mountApp, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { fileTab, resetLayout } from "./__tests__/tabs";
import { resetClosePreflightForTests } from "./state/closePreflight.svelte";
import { allCommands, commandContext } from "./state/commands";
import { assignOverride, hydrateOverrides } from "./state/keymapOverrides.svelte";
import {
  __testResetSessionDiscarded,
  __testResetSessionWrites,
  __testSetSessionLoad,
  clearRemoteApplyEmptyWindow,
} from "./state/store.svelte";
import { layout, type LeafNode } from "./state/tabs.svelte";
import { __resetWindowLifecycle } from "./state/windowLifecycle.svelte";

stubAppEnvironment();

const KEY_BRIDGE = readFileSync("../../../desktop/src-tauri/src/key_bridge.js", "utf8");
const MAC_DESKTOP_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const IPAD_DESKTOP_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
const IPAD_MOBILE_UA =
  "Mozilla/5.0 (iPad; CPU OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
const ANDROID_UA =
  "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Mobile Safari/537.36";

// A desktop older than the close preflight and its native decision, which
// reads its vocabulary: the page keeps its own close and hide there.
const OLDER_DESKTOP = ["native_vocabulary", "hide_window_from_close_confirm", "close_window_refusal", "request_close_window"];

// A phone app older than the close preflight, which reads its vocabulary:
// the page keeps its own close there.
const OLDER_PHONE = ["native_vocabulary", "mobile_back_to_computers", "request_close_window"];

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
  let savedHostState = false;
  let hadTauri = false;
  let prevTauri: unknown;
  let hadInternals = false;
  let prevInternals: unknown;

  function setupHost(opts: {
    userAgent: string;
    label: string;
    mobileBridge: boolean;
    tauri?: boolean;
    vocabularyCommands?: string[];
  }): void {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(opts.userAgent);
    const win = window as unknown as Record<string, unknown>;
    if (!savedHostState) {
      savedHostState = true;
      hadTauri = "__TAURI__" in win;
      prevTauri = win.__TAURI__;
      hadInternals = "__TAURI_INTERNALS__" in win;
      prevInternals = win.__TAURI_INTERNALS__;
    }
    for (const [type, listener, capture] of installedListeners.splice(0)) {
      window.removeEventListener(type, listener, capture);
    }
    delete win.__CHAN_KEY_BRIDGE__;
    delete win.__CHAN_KEY_BRIDGE_MODE__;
    if (opts.tauri === false) {
      delete win.__TAURI__;
      delete win.__TAURI_INTERNALS__;
    } else {
      win.__TAURI__ = {
        core: {
          invoke: (cmd: string) => {
            invokedIpc.push(cmd);
            if (cmd === "native_vocabulary" && opts.vocabularyCommands) {
              return Promise.resolve({ commands: opts.vocabularyCommands });
            }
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
    }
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
    if (savedHostState) {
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
      savedHostState = false;
    }
    vi.restoreAllMocks();
  });

  describe("empty single-pane tab close", () => {
    test("iPadOS: Cmd+W on an empty single pane emits zero close IPC while explicit app.window.close still closes", async () => {
      setupHost({ userAgent: IPAD_DESKTOP_UA, label: "main", mobileBridge: true, vocabularyCommands: OLDER_PHONE });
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

    test("iPadOS: on an app whose vocabulary cannot be read, explicit app.window.close closes nothing and says why", async () => {
      setupHost({ userAgent: IPAD_DESKTOP_UA, label: "main", mobileBridge: true });
      // The controller's status line outlives the app's unmount.
      onTestFinished(() => resetClosePreflightForTests());
      await mountApp();
      resetLayout([]);
      await settle();
      invokedIpc.splice(0);

      hostCommand("app.window.close");
      await drain();

      expect({
        closes: invokedIpc.filter((cmd) => cmd === "close_window_refusal" || cmd === "request_close_window"),
        status: document.querySelector(".close-status .status-text")?.textContent?.trim(),
      }).toEqual({
        closes: [],
        status: "the app has not confirmed this window yet, so it was not closed; try again in a moment",
      });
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

    test("iPadOS (mobile-mode UA): Cmd+/ splits, Cmd+W on empty pane is a no-op, and hide stays unavailable", async () => {
      setupHost({ userAgent: IPAD_MOBILE_UA, label: "main", mobileBridge: true });
      await mountApp();
      resetLayout([]);
      await settle();
      invokedIpc.splice(0);

      dispatchKey(document.body, { key: "/", code: "Slash", metaKey: true });
      await settle();
      const splitCount = Object.values(layout.nodes).filter((n): n is LeafNode => n.kind === "leaf").length;
      expect(splitCount, "Cmd+/ splits panes on iPad mobile-mode UA").toBe(2);

      resetLayout([]);
      await settle();
      invokedIpc.splice(0);
      dispatchKey(document.body, { key: "w", code: "KeyW", metaKey: true });
      await drain();
      expect(
        invokedIpc.filter((cmd) => cmd === "close_window_refusal" || cmd === "request_close_window"),
        "Cmd+W on empty pane does not close on iPad mobile-mode UA",
      ).toEqual([]);

      const hide = allCommands().find((command) => command.id === "app.window.hide");
      expect(hide?.available(commandContext())).toBe(false);
    });

    test("desktop control: app.tab.close on an empty single pane still checks refusal and closes the window", async () => {
      setupHost({ userAgent: MAC_DESKTOP_UA, label: "local::test", mobileBridge: false, vocabularyCommands: OLDER_DESKTOP });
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
      setupHost({ userAgent: MAC_DESKTOP_UA, label: "local::test", mobileBridge: false, vocabularyCommands: OLDER_DESKTOP });
      await mountApp();
      resetLayout([fileTab({ id: "tab-a", path: "README.md", content: "hello", saved: "hello" })]);
      await settle();

      assignOverride("app.window.hide", "Mod+J");
      invokedIpc.splice(0);

      dispatchKey(document.body, { key: "j", code: "KeyJ", metaKey: true });
      await vi.waitFor(() => expect(invokedIpc).toContain("hide_window_from_close_confirm"));
    });
  });

  describe("mobile shell detection and hide capability", () => {
    test("plain iPad and phone browsers without Tauri read false for isTauriMobileShell and canHideNativeWindow", () => {
      setupHost({ userAgent: IPAD_MOBILE_UA, label: "main", mobileBridge: false, tauri: false });
      expect(isTauriMobileShell(), "plain iPad browser is not a Tauri mobile shell").toBe(false);
      expect(canHideNativeWindow(), "plain iPad browser cannot hide native window").toBe(false);

      vi.spyOn(navigator, "userAgent", "get").mockReturnValue(ANDROID_UA);
      expect(isTauriMobileShell(), "plain Android browser is not a Tauri mobile shell").toBe(false);
      expect(canHideNativeWindow(), "plain Android browser cannot hide native window").toBe(false);
    });

    test("each isTauriMobileShell signal is pinned independently under Tauri", () => {
      setupHost({ userAgent: MAC_DESKTOP_UA, label: "main", mobileBridge: false });
      expect(isTauriMobileShell(), "main webview label alone detects Tauri mobile shell").toBe(true);
      expect(canHideNativeWindow(), "main label alone disables native hide without vocabulary").toBe(false);

      setupHost({ userAgent: MAC_DESKTOP_UA, label: "local::test", mobileBridge: true });
      expect(isTauriMobileShell(), "mobile key-bridge global alone detects Tauri mobile shell").toBe(true);
      expect(canHideNativeWindow(), "bridge global alone disables native hide without vocabulary").toBe(false);

      setupHost({ userAgent: IPAD_MOBILE_UA, label: "local::test", mobileBridge: false });
      expect(isTauriMobileShell(), "iPad mobile-mode UA alone detects Tauri mobile shell").toBe(true);

      setupHost({ userAgent: MAC_DESKTOP_UA, label: "local::test", mobileBridge: false });
      expect(isTauriMobileShell(), "desktop Tauri window is not a mobile shell").toBe(false);
      expect(canHideNativeWindow(), "desktop Tauri window allows native hide before vocabulary loads").toBe(true);
    });

    test("zero-arg canHideNativeWindow and hideWindowFromCloseConfirm obey cached host vocabulary", async () => {
      setupHost({
        userAgent: MAC_DESKTOP_UA,
        label: "local::test",
        mobileBridge: false,
        vocabularyCommands: ["reload_window"],
      });
      await hostVocabulary();
      invokedIpc.splice(0);

      expect(canHideNativeWindow(), "vocabulary without hide disables canHideNativeWindow").toBe(false);
      expect(await hideWindowFromCloseConfirm()).toBeNull();
      expect(
        invokedIpc.filter((cmd) => cmd === "hide_window_from_close_confirm"),
        "hideWindowFromCloseConfirm skips hide IPC when vocabulary lacks it",
      ).toEqual([]);

      resetHostVocabularyForTests();
      setupHost({
        userAgent: MAC_DESKTOP_UA,
        label: "local::test",
        mobileBridge: false,
        vocabularyCommands: ["hide_window_from_close_confirm"],
      });
      await hostVocabulary();
      invokedIpc.splice(0);

      expect(canHideNativeWindow(), "vocabulary with hide enables canHideNativeWindow").toBe(true);
      expect(await hideWindowFromCloseConfirm()).toBeNull();
      expect(invokedIpc).toEqual(["hide_window_from_close_confirm"]);
    });
  });
});
