// @vitest-environment jsdom
//
// A full-window cover blocks the app's own chords, and leaves the window's
// chords to the desktop. On chan-desktop for macOS the Computers screen is
// the menubar's View > Computers on Cmd+P, and WKWebView hands the
// menubar only a key the page did not cancel, so behind a cover the window
// key handler keeps the default of the menubar's window-level chords and
// stops them from reaching anything else in the page. Off macOS the key
// bridge claims Ctrl+Shift+P on the window's capture phase, before any page
// listener, so the launcher opens behind a cover there too, while the page
// still cancels every chord that reaches it. The buttons of a surface that
// paints over the raised covers keep Enter and Space: the close prompt's,
// and Copy text and Download on the recovery notice of a close nobody knows
// the end of, which must work while the window is reconnecting.
//
// jsdom has no menubar, so "the menubar gets it" reads as the keydown's
// default not being cancelled; "nothing in the app acts on it" reads as the
// key never reaching a window listener after the app's own.

import { readFileSync } from "node:fs";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

const host = vi.hoisted(() => ({ desktop: false }));

vi.mock("./api/desktop", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./api/desktop")>()),
  isTauriDesktop: () => host.desktop,
}));

// The desktop in this fixture predates the close preflight.
vi.mock("./state/closePreflightRegistration", async (original) => ({
  ...(await original<typeof import("./state/closePreflightRegistration")>()),
  closeHostMode: () => (host.desktop ? "legacy" : "browser"),
  mayMutateServerBeforeHost: () => true,
}));

import { mountApp, press, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { fileTab, resetLayout } from "./__tests__/tabs";
import { resolveCloseConfirm, uiCloseConfirm } from "./state/closeConfirm.svelte";
import { closeView } from "./state/closePreflight.svelte";
import { MAC_MENUBAR_WINDOW_CHORDS } from "./state/menubarChords";
import { closePaneTree, openPaneTree } from "./state/paneTree.svelte";
import { COVER_ROOT_ATTR, FULL_WINDOW_COVERS, launcherPanel, promptState, resolvePrompt, setCoverBlocking, uiPrompt, type FullWindowCover } from "./state/store.svelte";
import { layout, type LeafNode } from "./state/tabs.svelte";
import { __resetWindowLifecycle, markWindowHidden } from "./state/windowLifecycle.svelte";

stubAppEnvironment();

const MAC_UA = "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/605.1.15";
const LINUX_UA = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36";

const CMD_P: KeyboardEventInit = { key: "p", code: "KeyP", metaKey: true };

/// Every keydown that reaches the window's bubble phase, after the app's own
/// document listener: a key the cover stopped never arrives here.
let reachedWindow: KeyboardEvent[] = [];
const onWindowKey = (e: Event): void => {
  reachedWindow.push(e as KeyboardEvent);
};

function lowerCovers(): void {
  for (const cover of FULL_WINDOW_COVERS) setCoverBlocking(cover, false);
}

function tabIds(): string[] {
  return (layout.nodes[layout.rootId] as LeafNode).tabs.map((t) => t.id);
}

beforeEach(async () => {
  host.desktop = true;
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(MAC_UA);
  await mountApp();
  resetLayout([fileTab({ id: "a-file", path: "README.md", content: "hello", saved: "hello" })]);
  await settle();
  launcherPanel.open = false;
  reachedWindow = [];
  window.addEventListener("keydown", onWindowKey);
});

afterEach(async () => {
  window.removeEventListener("keydown", onWindowKey);
  closePaneTree();
  lowerCovers();
  launcherPanel.open = false;
  await unmountApp();
  vi.restoreAllMocks();
});

async function raise(cover: FullWindowCover): Promise<void> {
  setCoverBlocking(cover, true);
  await settle();
}

describe("chan-desktop on macOS", () => {
  test("baseline: with no cover up, the page leaves Cmd+P to the menubar", async () => {
    const event = press(CMD_P);
    await settle();
    expect(event.defaultPrevented).toBe(false);
  });

  for (const cover of FULL_WINDOW_COVERS) {
    test(`behind the ${cover} cover, Cmd+P keeps its default and stops in the page`, async () => {
      await raise(cover);

      const event = press(CMD_P);
      await settle();

      expect(event.defaultPrevented, "the menubar's Computers item gets the key").toBe(false);
      expect(reachedWindow, "nothing after the cover's guard sees it").toEqual([]);
    });
  }

  test.each(MAC_MENUBAR_WINDOW_CHORDS.map((c) => [c.item, c] as const))(
    "behind the reconnect cover, %s keeps its default",
    async (_item, chord) => {
      await raise("reconnect");

      const event = press({
        key: chord.option ? "\u02d9" : chord.shift ? chord.letter : chord.letter.toLowerCase(),
        code: `Key${chord.letter}`,
        metaKey: true,
        shiftKey: chord.shift,
        altKey: chord.option,
      });
      await settle();

      expect(event.defaultPrevented).toBe(false);
      expect(reachedWindow).toEqual([]);
    },
  );

  test.each<[string, KeyboardEventInit]>([
    ["Cmd+K (the command deck)", { key: "k", code: "KeyK", metaKey: true }],
    ["Cmd+Shift+P (the Rich Prompt)", { key: "P", code: "KeyP", metaKey: true, shiftKey: true }],
    ["Cmd+Ctrl+P", { key: "p", code: "KeyP", metaKey: true, ctrlKey: true }],
    ["Cmd+Option+P", { key: "\u03c0", code: "KeyP", metaKey: true, altKey: true }],
    ["Cmd+T (New Terminal reaches the page as a command)", { key: "t", code: "KeyT", metaKey: true }],
    ["Cmd+W (Close Window reaches the page as a command)", { key: "w", code: "KeyW", metaKey: true }],
    ["Cmd+A (Select All acts on the page)", { key: "a", code: "KeyA", metaKey: true }],
    ["Ctrl+P", { key: "p", code: "KeyP", ctrlKey: true }],
  ])("behind the reconnect cover, %s stays cancelled", async (_name, init) => {
    await raise("reconnect");

    const event = press(init);
    await settle();

    expect(event.defaultPrevented).toBe(true);
    expect(reachedWindow).toEqual([]);
    expect(launcherPanel.open).toBe(false);
  });

  test("behind the reconnect cover, the app's own chord does nothing", async () => {
    await raise("reconnect");

    press({ key: "d", code: "KeyD", ctrlKey: true });
    press({ key: "k", code: "KeyK", metaKey: true });
    await settle();

    expect(tabIds(), "Ctrl+D closed no tab").toEqual(["a-file"]);
    expect(launcherPanel.open, "Cmd+K opened no command deck").toBe(false);
  });

  test("Cmd+P typed on a Dvorak layout names the same menubar item", async () => {
    await raise("reconnect");

    // Dvorak puts P on the QWERTY R key.
    const event = press({ key: "p", code: "KeyR", metaKey: true });
    await settle();

    expect(event.defaultPrevented).toBe(false);
  });
});

describe("a browser tab on macOS", () => {
  test("behind the reconnect cover, Cmd+P stays cancelled so no print dialog opens", async () => {
    host.desktop = false;
    await raise("reconnect");

    const event = press(CMD_P);
    await settle();

    expect(event.defaultPrevented).toBe(true);
  });
});

describe("chan-desktop off macOS", () => {
  const invoked: string[] = [];
  const installed: Array<[string, EventListenerOrEventListenerObject, boolean]> = [];
  let hadTauri = false;
  let prevTauri: unknown;

  beforeEach(() => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(LINUX_UA);
    invoked.splice(0);
    const win = window as unknown as Record<string, unknown>;
    hadTauri = "__TAURI__" in win;
    prevTauri = win.__TAURI__;
  });

  afterEach(() => {
    for (const [type, listener, capture] of installed.splice(0)) {
      window.removeEventListener(type, listener, capture);
    }
    const win = window as unknown as Record<string, unknown>;
    delete win.__CHAN_KEY_BRIDGE__;
    if (hadTauri) {
      win.__TAURI__ = prevTauri;
    } else {
      delete win.__TAURI__;
    }
  });

  test("the key bridge toggles the launcher behind the reconnect cover; the page cancels the rest", async () => {
    const bridge = readFileSync("../../../desktop/src-tauri/src/key_bridge.js", "utf8");
    (window as unknown as { __TAURI__: unknown }).__TAURI__ = {
      core: {
        invoke: (cmd: string) => {
          invoked.push(cmd);
          return Promise.resolve();
        },
      },
    };
    const origAdd = window.addEventListener.bind(window);
    const addSpy = vi.spyOn(window, "addEventListener").mockImplementation(
      (type: string, listener: EventListenerOrEventListenerObject, options?: boolean | AddEventListenerOptions) => {
        const capture = typeof options === "boolean" ? options : Boolean(options?.capture);
        installed.push([type, listener, capture]);
        origAdd(type, listener, options);
      },
    );
    try {
      new Function("window", "location", "CustomEvent", "navigator", bridge)(
        window,
        { pathname: "/" },
        CustomEvent,
        { userAgent: LINUX_UA },
      );
    } finally {
      addSpy.mockRestore();
    }
    await raise("reconnect");

    const toggle = press({ key: "P", code: "KeyP", ctrlKey: true, shiftKey: true });
    const plain = press({ key: "p", code: "KeyP", ctrlKey: true });
    await settle();

    expect(invoked).toEqual(["toggle_launcher_panel"]);
    expect(toggle.defaultPrevented, "the bridge claimed the toggle").toBe(true);
    expect(plain.defaultPrevented, "plain Ctrl+P stays blocked behind the cover").toBe(true);
    expect(reachedWindow).toEqual([]);
  });
});

/// A cover's root raised over the window at `z`, standing in for the cover
/// itself: the guard reads only the raised covers and their roots' layers.
function coverRoot(cover: FullWindowCover, z: number): HTMLElement {
  const root = document.body.appendChild(document.createElement("div"));
  root.setAttribute(COVER_ROOT_ATTR, cover);
  root.style.position = "fixed";
  root.style.zIndex = String(z);
  setCoverBlocking(cover, true);
  return root;
}

/// Enter and Space on each button, as their keydowns reach the guard.
function keysOn(buttons: HTMLButtonElement[]): Array<[string, boolean]> {
  return buttons.flatMap((button) =>
    ["Enter", " "].map((key): [string, boolean] => {
      button.focus();
      const event = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true });
      button.dispatchEvent(event);
      return [`${JSON.stringify(key)} on ${button.textContent?.trim()}`, event.defaultPrevented];
    }),
  );
}

describe("the close prompt over a cover", () => {
  test("Enter and Space on its buttons keep their activation, and on a button under the cover do not", async () => {
    markWindowHidden();
    await settle();
    // jsdom applies no stylesheet: the layers the stylesheets set go inline.
    const cover = document.querySelector<HTMLElement>('[data-cover="session-ended"]');
    expect(cover, "the session-ended cover is up").not.toBeNull();
    cover!.style.zIndex = "30001";
    void uiCloseConfirm();
    await settle();
    const prompt = document.querySelector<HTMLElement>('[role="alertdialog"][aria-label="Close this window?"]')!;
    prompt.style.zIndex = "30002";
    const under = document.body.appendChild(document.createElement("button"));
    try {
      const buttons = [...prompt.querySelectorAll<HTMLButtonElement>("button")];
      expect(buttons.map((button) => button.textContent?.trim())).toEqual(["Hide", "Close", "Cancel"]);
      for (const button of buttons) {
        for (const key of ["Enter", " "]) {
          button.focus();
          const event = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true });
          button.dispatchEvent(event);
          expect(event.defaultPrevented, `${JSON.stringify(key)} on ${button.textContent?.trim()}`).toBe(false);
        }
      }
      const blocked = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
      under.dispatchEvent(blocked);
      expect(blocked.defaultPrevented, "Enter on a button under the cover").toBe(true);
    } finally {
      under.remove();
      resolveCloseConfirm("cancel");
      __resetWindowLifecycle();
      await settle();
    }
  });

  test("Enter and Space on its buttons are cancelled under the screen lock, which paints over it", async () => {
    markWindowHidden();
    await settle();
    document.querySelector<HTMLElement>('[data-cover="session-ended"]')!.style.zIndex = "30001";
    void uiCloseConfirm();
    await settle();
    const prompt = document.querySelector<HTMLElement>('[role="alertdialog"][aria-label="Close this window?"]')!;
    prompt.style.zIndex = "30002";
    const lock = coverRoot("screensaver", 39000);
    try {
      const keys = keysOn([...prompt.querySelectorAll<HTMLButtonElement>("button")]);
      expect(keys.length).toBe(6);
      for (const [key, cancelled] of keys) expect(cancelled, key).toBe(true);
    } finally {
      lock.remove();
      resolveCloseConfirm("cancel");
      __resetWindowLifecycle();
      await settle();
    }
  });
});

describe("the close's recovery notice over the reconnect cover", () => {
  test("Enter and Space on Copy text and Download keep their activation, and under the screen lock do not", async () => {
    // The close controller's view of a close nobody knows the end of.
    closeView.phase = "inert";
    closeView.recovery = [{ tabId: "a-file", name: "README.md" }];
    await settle();
    const band = document.querySelector<HTMLElement>(".close-notices");
    expect(band?.classList.contains("recovery"), "the notice's band rises with the notice in it").toBe(true);
    // jsdom applies no stylesheet: the layers the stylesheets set go inline.
    band!.style.zIndex = "30002";
    const cover = coverRoot("reconnect", 30000);
    const under = document.body.appendChild(document.createElement("button"));
    let lock: HTMLElement | null = null;
    try {
      const buttons = [...band!.querySelectorAll<HTMLButtonElement>(".inert-notice button")];
      expect(buttons.map((button) => button.textContent?.trim())).toEqual(["Copy text", "Download"]);
      const overCover = keysOn(buttons);
      const blocked = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
      under.dispatchEvent(blocked);
      lock = coverRoot("screensaver", 39000);
      const underLock = keysOn(buttons);

      expect({
        overCover: overCover.map(([, cancelled]) => cancelled),
        underTheCover: blocked.defaultPrevented,
        underLock: underLock.map(([, cancelled]) => cancelled),
      }).toEqual({
        overCover: [false, false, false, false],
        underTheCover: true,
        underLock: [true, true, true, true],
      });
    } finally {
      lock?.remove();
      cover.remove();
      under.remove();
      closeView.phase = "idle";
      closeView.recovery = [];
      await settle();
    }
  });
});

describe("an app-root dialog under the reconnect cover", () => {
  test("Enter and Space on its buttons are cancelled, the cover painting over it", async () => {
    void uiPrompt("Name");
    await settle();
    const dialog = document.querySelector<HTMLElement>('.modal[role="dialog"]')!;
    expect(dialog.parentElement?.style.zIndex, "the dialogs' stack sets its layer inline").toBe("26000");
    const cover = coverRoot("reconnect", 30000);
    try {
      const keys = keysOn([...dialog.querySelectorAll<HTMLButtonElement>("button")]);
      expect(keys.length).toBeGreaterThan(0);
      for (const [key, cancelled] of keys) expect(cancelled, key).toBe(true);
    } finally {
      cover.remove();
      if (promptState.open) resolvePrompt(null);
      await settle();
    }
  });
});

function pressOn(target: EventTarget, init: KeyboardEventInit): KeyboardEvent {
  const event = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...init });
  target.dispatchEvent(event);
  return event;
}

describe("the open pane tree leaves window and browser chords alone", () => {
  function behindTreeEditor(): HTMLElement {
    const panel = document.querySelector<HTMLElement>(".pane-tree");
    expect(panel, "the pane tree panel is mounted").not.toBeNull();
    const editor = document.querySelector<HTMLElement>(".cm-content");
    expect(editor, "a CodeMirror editor is mounted behind the pane tree").not.toBeNull();
    expect(panel!.contains(editor), "the editor sits outside the pane tree panel").toBe(false);
    return editor!;
  }

  test.each(MAC_MENUBAR_WINDOW_CHORDS.map((c) => [c.item, c] as const))(
    "macOS desktop: %s keeps its default on body and editor targets while the pane tree is open",
    async (_item, chord) => {
      openPaneTree();
      await settle();
      const editor = behindTreeEditor();
      const init: KeyboardEventInit = {
        key: chord.option ? "\u02d9" : chord.shift ? chord.letter : chord.letter.toLowerCase(),
        code: `Key${chord.letter}`,
        metaKey: true,
        shiftKey: chord.shift,
        altKey: chord.option,
      };

      const bodyEvent = pressOn(document.body, init);
      const editorEvent = pressOn(editor, init);
      await settle();

      expect(bodyEvent.defaultPrevented, "body target keeps menubar default").toBe(false);
      expect(editorEvent.defaultPrevented, "behind-tree editor target keeps menubar default").toBe(false);
      expect(reachedWindow, "the pane tree stops menubar chords from bubbling to window listeners").toEqual([]);
    },
  );

  test("macOS desktop: Cmd+` keeps its default on body and editor targets while the pane tree is open", async () => {
    openPaneTree();
    await settle();
    const editor = behindTreeEditor();
    const init: KeyboardEventInit = { key: "`", code: "Backquote", metaKey: true };

    const bodyEvent = pressOn(document.body, init);
    const editorEvent = pressOn(editor, init);
    await settle();

    expect(bodyEvent.defaultPrevented, "body target keeps Cmd+` default").toBe(false);
    expect(editorEvent.defaultPrevented, "behind-tree editor keeps Cmd+` default").toBe(false);
    expect(reachedWindow).toEqual([]);
  });

  test("macOS desktop: editing chords stay cancelled behind the tree on an editor, not on body", async () => {
    openPaneTree();
    await settle();
    const editor = behindTreeEditor();
    const cmdA: KeyboardEventInit = { key: "a", code: "KeyA", metaKey: true };

    const bodyEvent = pressOn(document.body, cmdA);
    const editorEvent = pressOn(editor, cmdA);
    await settle();

    expect(bodyEvent.defaultPrevented, "body target does not cancel editing chords").toBe(false);
    expect(editorEvent.defaultPrevented, "behind-tree editor cancels editing chords").toBe(true);
    expect(reachedWindow).toEqual([]);
  });

  test("browser: Ctrl+R on body keeps its default while the pane tree is open, and behind-tree Cmd+P stays cancelled", async () => {
    host.desktop = false;
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(LINUX_UA);
    openPaneTree();
    await settle();

    const ctrlR = pressOn(document.body, { key: "r", code: "KeyR", ctrlKey: true });
    const ctrlL = pressOn(document.body, { key: "l", code: "KeyL", ctrlKey: true });
    await settle();

    expect(ctrlR.defaultPrevented, "browser Ctrl+R on body keeps its default").toBe(false);
    expect(ctrlL.defaultPrevented, "browser Ctrl+L on body keeps its default").toBe(false);

    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(MAC_UA);
    const editor = behindTreeEditor();
    const browserCmdP = pressOn(editor, CMD_P);
    await settle();

    expect(browserCmdP.defaultPrevented, "plain macOS browser does not exempt Cmd+P behind the tree").toBe(true);
    expect(reachedWindow).toEqual([]);
  });
});
