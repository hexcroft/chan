// @vitest-environment jsdom
//
// Mounted regression test for mobile key bridge + PaneTreeOverlay keyboard
// ownership: installing the shipped key_bridge.js in mobile mode BEFORE the
// SPA mounts must still yield workspace close/split/reload chords while the
// pane tree owns input (Filter tabs focus and page-level focus-repair
// fallback), keep Mod+Shift+H suppressed, and restore close/split once the
// tree is dismissed. A tab's close drains and takes the page's close slot
// before it removes the tab, so the layout is read once a close a chord
// started has had its turns, behind the tree and after it alike.

import { readFileSync } from "node:fs";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

const desktopMocks = vi.hoisted(() => ({
  reloadWindow: vi.fn(async () => {}),
  hideWindowFromCloseConfirm: vi.fn(async () => null),
}));

vi.mock("../api/desktop", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../api/desktop")>()),
  isTauriDesktop: () => true,
  reloadWindow: desktopMocks.reloadWindow,
  hideWindowFromCloseConfirm: desktopMocks.hideWindowFromCloseConfirm,
}));

import { closesSettled, mountApp, settle, stubAppEnvironment, unmountApp } from "../__tests__/app";
import { fileTab, resetLayout } from "../__tests__/tabs";
import { closePaneTree } from "./paneTree.svelte";
import { cancelPaneMode, layout, paneMode, type LeafNode } from "./tabs.svelte";

stubAppEnvironment();

const KEY_BRIDGE = readFileSync("../../../desktop/src-tauri/src/key_bridge.js", "utf8");
const IPAD_DESKTOP_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
const ANDROID_UA =
  "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Mobile Safari/537.36";

function leafPanes(): LeafNode[] {
  return Object.values(layout.nodes).filter((n): n is LeafNode => n.kind === "leaf");
}

function layoutSnapshot(): Array<{ paneId: string; tabs: string[] }> {
  return leafPanes()
    .map((p) => ({ paneId: p.id, tabs: p.tabs.map((t) => t.id) }))
    .sort((a, b) => a.paneId.localeCompare(b.paneId));
}

function dispatchKey(target: EventTarget, init: KeyboardEventInit): KeyboardEvent {
  const event = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...init });
  target.dispatchEvent(event);
  return event;
}

describe("mobile key bridge yields to an open PaneTreeOverlay", () => {
  const installedListeners: Array<[string, EventListenerOrEventListenerObject, boolean]> = [];
  const invokedIpc: string[] = [];
  let hadTauri = false;
  let prevTauri: unknown;

  function installMobileBridge(userAgent: string): void {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(userAgent);
    const win = window as unknown as Record<string, unknown>;
    hadTauri = "__TAURI__" in win;
    prevTauri = win.__TAURI__;
    win.__TAURI__ = {
      core: {
        invoke: (cmd: string) => {
          invokedIpc.push(cmd);
          return Promise.resolve();
        },
      },
    };
    const origAdd = window.addEventListener.bind(window);
    const addSpy = vi.spyOn(window, "addEventListener").mockImplementation(
      (type: string, listener: EventListenerOrEventListenerObject, options?: boolean | AddEventListenerOptions) => {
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
        { userAgent },
      );
    } finally {
      addSpy.mockRestore();
    }
    expect(installedListeners).toHaveLength(1);
    expect(installedListeners[0][0]).toBe("keydown");
    expect(installedListeners[0][2]).toBe(true);
  }

  beforeEach(() => {
    invokedIpc.splice(0);
    desktopMocks.reloadWindow.mockClear();
    desktopMocks.hideWindowFromCloseConfirm.mockClear();
  });

  afterEach(async () => {
    cancelPaneMode();
    closePaneTree();
    await unmountApp();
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
    vi.restoreAllMocks();
  });

  test("iPadOS: Cmd+W, Cmd+/, Cmd+R, and Cmd+Shift+H do not act behind the open pane tree, then close and split work after dismiss", async () => {
    installMobileBridge(IPAD_DESKTOP_UA);
    await mountApp();
    resetLayout([
      fileTab({ id: "tab-a", path: "A.md", content: "alpha", saved: "alpha" }),
      fileTab({ id: "tab-b", path: "B.md", content: "beta", saved: "beta" }),
    ]);
    await settle();
    const initial = layoutSnapshot();
    expect(initial).toHaveLength(1);
    expect(initial[0].tabs).toEqual(["tab-a", "tab-b"]);
    invokedIpc.splice(0);

    // Open pane tree with Cmd+Shift+A.
    dispatchKey(document.body, { key: "A", code: "KeyA", metaKey: true, shiftKey: true });
    await closesSettled();
    const filterInput = document.querySelector<HTMLInputElement>('.pane-tree input[role="combobox"]');
    expect(filterInput, "pane tree opened with Filter tabs input").not.toBeNull();
    filterInput!.focus();
    expect(document.activeElement).toBe(filterInput);

    // Chords while Filter tabs input holds focus must NOT close, split, reload, or hide behind the tree.
    dispatchKey(filterInput!, { key: "w", code: "KeyW", metaKey: true });
    dispatchKey(filterInput!, { key: "/", code: "Slash", metaKey: true });
    dispatchKey(filterInput!, { key: "r", code: "KeyR", metaKey: true });
    dispatchKey(filterInput!, { key: "H", code: "KeyH", metaKey: true, shiftKey: true });
    await closesSettled();
    expect(layoutSnapshot(), "tabs and panes stay intact while filter holds focus").toEqual(initial);
    expect(desktopMocks.reloadWindow).not.toHaveBeenCalled();
    expect(desktopMocks.hideWindowFromCloseConfirm).not.toHaveBeenCalled();
    expect(invokedIpc).toEqual([]);

    // Focus-repair page fallback (target is document.body while tree is still open).
    filterInput!.blur();
    dispatchKey(document.body, { key: "w", code: "KeyW", metaKey: true });
    dispatchKey(document.body, { key: "/", code: "Slash", metaKey: true });
    dispatchKey(document.body, { key: "H", code: "KeyH", metaKey: true, shiftKey: true });
    await closesSettled();
    expect(layoutSnapshot(), "tabs and panes stay intact during focus-repair fallback").toEqual(initial);
    expect(desktopMocks.hideWindowFromCloseConfirm).not.toHaveBeenCalled();

    // Dismiss pane tree with Escape; split and close must work again.
    dispatchKey(document.body, { key: "Escape", code: "Escape" });
    await closesSettled();
    expect(document.querySelector(".pane-tree")).toBeNull();

    dispatchKey(document.body, { key: "/", code: "Slash", metaKey: true });
    await closesSettled();
    expect(leafPanes().length, "Cmd+/ splits again after dismissing the pane tree").toBe(2);

    // Focus back on the pane with the two tabs and close one with Cmd+W.
    const originalPane = leafPanes().find((p) => p.id === initial[0].paneId)!;
    layout.activePaneId = originalPane.id;
    await settle();
    dispatchKey(document.body, { key: "w", code: "KeyW", metaKey: true });
    await closesSettled();
    const afterClose = layout.nodes[originalPane.id];
    expect(afterClose?.kind).toBe("leaf");
    expect((afterClose as LeafNode).tabs.map((t) => t.id)).toHaveLength(1);
    expect(invokedIpc).toEqual([]);
  });

  test("Android: Ctrl+Shift+W, Ctrl+Shift+R, and Ctrl+Shift+H do not act behind the open pane tree, then Ctrl+Shift+W closes after dismiss", async () => {
    installMobileBridge(ANDROID_UA);
    await mountApp();
    resetLayout([
      fileTab({ id: "tab-a", path: "A.md", content: "alpha", saved: "alpha" }),
      fileTab({ id: "tab-b", path: "B.md", content: "beta", saved: "beta" }),
    ]);
    await settle();
    const initial = layoutSnapshot();
    expect(initial).toHaveLength(1);
    expect(initial[0].tabs).toEqual(["tab-a", "tab-b"]);
    invokedIpc.splice(0);

    dispatchKey(document.body, { key: "A", code: "KeyA", ctrlKey: true, shiftKey: true });
    await closesSettled();
    const filterInput = document.querySelector<HTMLInputElement>('.pane-tree input[role="combobox"]');
    expect(filterInput, "pane tree opened on Android").not.toBeNull();
    filterInput!.focus();

    dispatchKey(filterInput!, { key: "W", code: "KeyW", ctrlKey: true, shiftKey: true });
    dispatchKey(filterInput!, { key: "R", code: "KeyR", ctrlKey: true, shiftKey: true });
    dispatchKey(filterInput!, { key: "H", code: "KeyH", ctrlKey: true, shiftKey: true });
    await closesSettled();
    expect(layoutSnapshot(), "tabs stay intact behind open pane tree on Android").toEqual(initial);
    expect(desktopMocks.reloadWindow).not.toHaveBeenCalled();
    expect(desktopMocks.hideWindowFromCloseConfirm).not.toHaveBeenCalled();
    expect(invokedIpc).toEqual([]);

    dispatchKey(filterInput!, { key: "Escape", code: "Escape" });
    await closesSettled();
    expect(document.querySelector(".pane-tree")).toBeNull();

    dispatchKey(document.body, { key: "W", code: "KeyW", ctrlKey: true, shiftKey: true });
    await closesSettled();
    const after = layoutSnapshot();
    expect(after).toHaveLength(1);
    expect(after[0].tabs).toHaveLength(1);
    expect(invokedIpc).toEqual([]);
  });

  test("iPadOS: refocused .cm-content editor behind an open pane tree yields Cmd+/ and suppresses Cmd+Shift+H, then Escape restores Cmd+/", async () => {
    installMobileBridge(IPAD_DESKTOP_UA);
    await mountApp();
    resetLayout([
      fileTab({ id: "tab-a", path: "A.md", content: "alpha", saved: "alpha" }),
      fileTab({ id: "tab-b", path: "B.md", content: "beta", saved: "beta" }),
    ]);
    await settle();
    await vi.waitFor(() => expect(document.querySelector(".cm-content")).not.toBeNull());
    const initial = layoutSnapshot();
    expect(initial).toHaveLength(1);
    expect(initial[0].tabs).toEqual(["tab-a", "tab-b"]);
    invokedIpc.splice(0);

    dispatchKey(document.body, { key: "A", code: "KeyA", metaKey: true, shiftKey: true });
    await closesSettled();
    const panel = document.querySelector(".pane-tree");
    expect(panel, "pane tree is open").not.toBeNull();

    // Simulate reopening/refocusing the editor behind the still-open pane tree.
    const cmContent = document.querySelector<HTMLElement>(".cm-content")!;
    cmContent.tabIndex = 0;
    cmContent.focus();
    expect(document.activeElement?.closest(".cm-content"), "focus moved into editor behind pane tree").not.toBeNull();
    expect(panel!.contains(document.activeElement), "focus is outside pane tree").toBe(false);
    expect(document.querySelector(".pane-tree"), "pane tree remains open").not.toBeNull();

    dispatchKey(cmContent, { key: "/", code: "Slash", metaKey: true });
    dispatchKey(cmContent, { key: "w", code: "KeyW", metaKey: true });
    dispatchKey(cmContent, { key: "r", code: "KeyR", metaKey: true });
    const hideEvent = dispatchKey(cmContent, { key: "H", code: "KeyH", metaKey: true, shiftKey: true });
    await closesSettled();

    expect(layoutSnapshot(), "Cmd+/ and Cmd+W on refocused editor behind open pane tree must not act").toEqual(initial);
    expect(desktopMocks.reloadWindow, "Cmd+R on refocused editor behind open pane tree must not reload").not.toHaveBeenCalled();
    expect(document.querySelector(".pane-tree"), "pane tree stays open").not.toBeNull();
    expect(hideEvent.defaultPrevented, "Cmd+Shift+H stays absorbed").toBe(true);
    expect(desktopMocks.hideWindowFromCloseConfirm).not.toHaveBeenCalled();
    expect(invokedIpc).toEqual([]);

    dispatchKey(cmContent, { key: "Escape", code: "Escape" });
    await closesSettled();
    expect(document.querySelector(".pane-tree"), "Escape from refocused editor closes pane tree").toBeNull();

    dispatchKey(document.body, { key: "/", code: "Slash", metaKey: true });
    await closesSettled();
    expect(leafPanes().length, "Cmd+/ splits again after dismissing the pane tree").toBe(2);
    expect(invokedIpc).toEqual([]);
  });

  test("Android: refocused .cm-content editor behind an open pane tree yields Ctrl+Shift+W and suppresses Ctrl+Shift+H, then Escape restores Ctrl+Shift+W", async () => {
    installMobileBridge(ANDROID_UA);
    await mountApp();
    resetLayout([
      fileTab({ id: "tab-a", path: "A.md", content: "alpha", saved: "alpha" }),
      fileTab({ id: "tab-b", path: "B.md", content: "beta", saved: "beta" }),
    ]);
    await settle();
    await vi.waitFor(() => expect(document.querySelector(".cm-content")).not.toBeNull());
    const initial = layoutSnapshot();
    expect(initial).toHaveLength(1);
    expect(initial[0].tabs).toEqual(["tab-a", "tab-b"]);
    invokedIpc.splice(0);

    dispatchKey(document.body, { key: "A", code: "KeyA", ctrlKey: true, shiftKey: true });
    await closesSettled();
    const panel = document.querySelector(".pane-tree");
    expect(panel, "pane tree is open on Android").not.toBeNull();

    // Simulate reopening/refocusing the editor behind the still-open pane tree.
    const cmContent = document.querySelector<HTMLElement>(".cm-content")!;
    cmContent.tabIndex = 0;
    cmContent.focus();
    expect(document.activeElement?.closest(".cm-content"), "focus moved into editor behind pane tree").not.toBeNull();
    expect(panel!.contains(document.activeElement), "focus is outside pane tree").toBe(false);
    expect(document.querySelector(".pane-tree"), "pane tree remains open").not.toBeNull();

    dispatchKey(cmContent, { key: "W", code: "KeyW", ctrlKey: true, shiftKey: true });
    dispatchKey(cmContent, { key: "R", code: "KeyR", ctrlKey: true, shiftKey: true });
    const hideEvent = dispatchKey(cmContent, { key: "H", code: "KeyH", ctrlKey: true, shiftKey: true });
    await closesSettled();

    expect(layoutSnapshot(), "Ctrl+Shift+W on refocused editor behind open pane tree must not close tab").toEqual(initial);
    expect(desktopMocks.reloadWindow, "Ctrl+Shift+R on refocused editor behind open pane tree must not reload").not.toHaveBeenCalled();
    expect(document.querySelector(".pane-tree"), "pane tree stays open").not.toBeNull();
    expect(hideEvent.defaultPrevented, "Ctrl+Shift+H stays absorbed").toBe(true);
    expect(desktopMocks.hideWindowFromCloseConfirm).not.toHaveBeenCalled();
    expect(invokedIpc).toEqual([]);

    dispatchKey(cmContent, { key: "Escape", code: "Escape" });
    await closesSettled();
    expect(document.querySelector(".pane-tree"), "Escape from refocused editor closes pane tree").toBeNull();

    dispatchKey(document.body, { key: "W", code: "KeyW", ctrlKey: true, shiftKey: true });
    await closesSettled();
    const after = layoutSnapshot();
    expect(after).toHaveLength(1);
    expect(after[0].tabs).toHaveLength(1);
    expect(invokedIpc).toEqual([]);
  });

  function draftLeafCount(): number {
    if (!paneMode.draft) return 0;
    return Object.values(paneMode.draft.nodes).filter((n) => n.kind === "leaf").length;
  }

  test("iPadOS: Hybrid Nav keeps Cmd+R from reloading, suppresses Cmd+Shift+H, and restores Cmd+R after Escape", async () => {
    installMobileBridge(IPAD_DESKTOP_UA);
    await mountApp();
    resetLayout([
      fileTab({ id: "tab-a", path: "A.md", content: "alpha", saved: "alpha" }),
      fileTab({ id: "tab-b", path: "B.md", content: "beta", saved: "beta" }),
    ]);
    await settle();
    invokedIpc.splice(0);

    dispatchKey(document.body, { key: ".", code: "Period", metaKey: true });
    await settle();
    expect(paneMode.active, "Cmd+. entered Hybrid Nav").toBe(true);

    dispatchKey(document.body, { key: "/", code: "Slash" });
    await settle();
    expect(draftLeafCount(), "Hybrid Nav staged a split").toBe(2);

    dispatchKey(document.body, { key: "r", code: "KeyR", metaKey: true });
    await settle();
    expect(desktopMocks.reloadWindow, "Cmd+R must not reload while Hybrid Nav is active").not.toHaveBeenCalled();
    expect(invokedIpc, "zero reload/recovery IPC while Hybrid Nav is active").toEqual([]);
    expect(paneMode.active, "Hybrid Nav stays active").toBe(true);
    expect(draftLeafCount(), "staged draft survives Cmd+R").toBe(2);

    const hideEvent = dispatchKey(document.body, { key: "H", code: "KeyH", metaKey: true, shiftKey: true });
    await settle();
    expect(hideEvent.defaultPrevented, "Cmd+Shift+H stays absorbed during Hybrid Nav").toBe(true);
    expect(desktopMocks.hideWindowFromCloseConfirm).not.toHaveBeenCalled();
    expect(invokedIpc).toEqual([]);
    expect(paneMode.active).toBe(true);

    dispatchKey(document.body, { key: "Escape", code: "Escape" });
    await settle();
    expect(paneMode.active, "Escape exits Hybrid Nav").toBe(false);

    dispatchKey(document.body, { key: "r", code: "KeyR", metaKey: true });
    await settle();
    expect(desktopMocks.reloadWindow, "Cmd+R reaches reloadWindow after exiting Hybrid Nav").toHaveBeenCalledTimes(1);
  });

  test("Android: Hybrid Nav keeps Ctrl+Shift+R from reloading, suppresses Ctrl+Shift+H, and restores Ctrl+Shift+R after Escape", async () => {
    installMobileBridge(ANDROID_UA);
    await mountApp();
    resetLayout([
      fileTab({ id: "tab-a", path: "A.md", content: "alpha", saved: "alpha" }),
      fileTab({ id: "tab-b", path: "B.md", content: "beta", saved: "beta" }),
    ]);
    await settle();
    invokedIpc.splice(0);

    dispatchKey(document.body, { key: ".", code: "Period", ctrlKey: true });
    await settle();
    expect(paneMode.active, "Ctrl+. entered Hybrid Nav").toBe(true);

    dispatchKey(document.body, { key: "/", code: "Slash" });
    await settle();
    expect(draftLeafCount(), "Hybrid Nav staged a split").toBe(2);

    dispatchKey(document.body, { key: "R", code: "KeyR", ctrlKey: true, shiftKey: true });
    await settle();
    expect(desktopMocks.reloadWindow, "Ctrl+Shift+R must not reload while Hybrid Nav is active").not.toHaveBeenCalled();
    expect(invokedIpc, "zero reload/recovery IPC while Hybrid Nav is active").toEqual([]);
    expect(paneMode.active, "Hybrid Nav stays active").toBe(true);
    expect(draftLeafCount(), "staged draft survives Ctrl+Shift+R").toBe(2);

    const hideEvent = dispatchKey(document.body, { key: "H", code: "KeyH", ctrlKey: true, shiftKey: true });
    await settle();
    expect(hideEvent.defaultPrevented, "Ctrl+Shift+H stays absorbed during Hybrid Nav").toBe(true);
    expect(desktopMocks.hideWindowFromCloseConfirm).not.toHaveBeenCalled();
    expect(invokedIpc).toEqual([]);
    expect(paneMode.active).toBe(true);

    dispatchKey(document.body, { key: "Escape", code: "Escape" });
    await settle();
    expect(paneMode.active, "Escape exits Hybrid Nav").toBe(false);

    dispatchKey(document.body, { key: "R", code: "KeyR", ctrlKey: true, shiftKey: true });
    await settle();
    expect(desktopMocks.reloadWindow, "Ctrl+Shift+R reaches reloadWindow after exiting Hybrid Nav").toHaveBeenCalledTimes(1);
  });
});
