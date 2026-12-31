// The desktop's injected keyboard scripts follow the same layout contract as
// the workspace app's `shortcutKey`. Each script is read out of the file that
// ships it and executed against an isolated host, so these are the chords the
// desktop runs, not a copy of them: KEY_BRIDGE_JS (every workspace window),
// the launcher's reload bridge, and the connecting page's close keys.
//
// Two kinds of check. Explicit cases pin what a keystroke from a published
// layout does. The differential case runs every shared layout vector twice,
// once as typed on its layout and once as the US-QWERTY key naming the same
// symbol, and requires the bridge to do the same thing both times: a chord
// follows the symbol, never the position.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { readFileSync } from "node:fs";
import { KEY_VECTORS, type KeyVector } from "@chan/web-shared/keyboard-vectors";

const KEY_BRIDGE = readFileSync("../../../desktop/src-tauri/src/key_bridge.js", "utf8");
// Contract: mobile/common/src/boot.rs prepends the mobile mode prefix ahead of key_bridge.js; read the shipped Rust source to execute the exact combined script.
const MOBILE_BOOT_RS = readFileSync("../../../mobile/common/src/boot.rs", "utf8");
const RELOAD_BRIDGE = readFileSync(
  "../../../desktop/src-tauri/src/launcher_bridge.js",
  "utf8",
);
const CONNECTING_JS = readFileSync("../../../desktop/src/connecting.js", "utf8");
const CONNECTING_HTML = readFileSync("../../../desktop/src/connecting.html", "utf8");

const MAC_UA = "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)";
const LINUX_UA = "Mozilla/5.0 (X11; Linux x86_64)";
const WINDOWS_UA = "Mozilla/5.0 (Windows NT 10.0; Win64; x64)";

type KeyInit = KeyboardEventInit & { altGraph?: boolean };

type BridgeOutcome = { commands: string[]; ipc: string[]; prevented: boolean };

function keydown({ altGraph, ...init }: KeyInit): KeyboardEvent {
  return new KeyboardEvent("keydown", {
    cancelable: true,
    ...init,
    modifierAltGraph: altGraph ?? false,
  });
}

type BridgeHostOptions = {
  mobile?: boolean;
  withoutTauri?: boolean;
  pathname?: string;
  windowKind?: string;
  top?: object;
  throwOnTop?: boolean;
  script?: string;
  evalCount?: number;
};

/// Build a fresh isolated window host with an active `__TAURI__.core.invoke`
/// recorder (matching `withGlobalTauri: true` on desktop, iOS, and Android)
/// and evaluate the bridge script against it.
function runBridgeOnHost(
  init: KeyInit,
  userAgent: string,
  opts: BridgeHostOptions = {},
): BridgeOutcome & { listenerCount: number } {
  const commands: string[] = [];
  const ipc: string[] = [];
  const listeners: Array<(e: KeyboardEvent) => void> = [];
  const host: Record<string, unknown> = {
    addEventListener: (type: string, fn: (e: KeyboardEvent) => void) => {
      if (type === "keydown") listeners.push(fn);
    },
    dispatchEvent: (e: CustomEvent<{ name: string; index?: number }>) => {
      const { name, index } = e.detail;
      commands.push(index === undefined ? name : `${name}:${index}`);
      return true;
    },
    __TAURI__: {
      core: {
        invoke: (cmd: string) => {
          ipc.push(cmd);
          return Promise.resolve();
        },
      },
    },
  };
  if (opts.withoutTauri) delete host.__TAURI__;
  if (opts.mobile) {
    host.__CHAN_KEY_BRIDGE_MODE__ = "mobile";
  }
  if (opts.windowKind !== undefined) {
    host.__CHAN_WINDOW_KIND__ = opts.windowKind;
  }
  if (opts.throwOnTop) {
    Object.defineProperty(host, "top", {
      get() {
        throw new DOMException("Blocked a frame from accessing a cross-origin frame.", "SecurityError");
      },
    });
  } else if (opts.top !== undefined) {
    host.top = opts.top;
  }
  const script = opts.script ?? KEY_BRIDGE;
  const count = opts.evalCount ?? 1;
  for (let i = 0; i < count; i++) {
    new Function("window", "location", "CustomEvent", "navigator", script)(
      host,
      { pathname: opts.pathname ?? "/" },
      CustomEvent,
      { userAgent },
    );
  }
  const event = keydown(init);
  for (const fn of listeners) fn(event);
  return { commands, ipc, prevented: event.defaultPrevented, listenerCount: listeners.length };
}

/// Run KEY_BRIDGE_JS on a fresh host and press one key. The host records
/// command events and IPC invokes, so a duplicate dispatch is visible.
function pressKeyBridge(init: KeyInit, platform: boolean | string): BridgeOutcome {
  const userAgent = typeof platform === "string" ? platform : platform ? MAC_UA : LINUX_UA;
  const { commands, ipc, prevented } = runBridgeOnHost(init, userAgent);
  return { commands, ipc, prevented };
}

const CMD = { metaKey: true };

describe.each(["desktop", "mobile"])("%s VNC focus on Apple keyboards", (mode) => {
  afterEach(() => { document.body.replaceChildren(); });

  test.each([
    ["f", "KeyF", "app.find.open"],
    ["g", "KeyG", "app.find.next"],
    ["[", "BracketLeft", "app.pane.prev"],
    ["]", "BracketRight", "app.pane.next"],
    ["/", "Slash", "app.pane.splitRight"],
  ])("releases Ctrl+%s only to an active VNC tab and retains Command", (key, code, command) => {
    const root = document.createElement("div");
    root.className = "vnc-tab active";
    const canvas = document.createElement("canvas");
    canvas.tabIndex = 0;
    root.append(canvas);
    document.body.append(root);
    canvas.focus();
    expect(document.activeElement).toBe(canvas);
    const script = mode === "mobile" ? extractMobileKeyBridgeScript() : KEY_BRIDGE;
    const press = (metaKey: boolean) => runBridgeOnHost(
      { key, code, metaKey, ctrlKey: !metaKey }, mode === "mobile" ? IPAD_MOBILE_UA : MAC_UA, { script },
    );
    expect(press(false)).toMatchObject({ commands: [], prevented: false });
    expect(press(true)).toMatchObject({ commands: [command], prevented: true });
    root.classList.remove("active");
    expect(press(false)).toMatchObject({ commands: [command], prevented: true });
  });
});

describe.each([
  ["macOS", MAC_UA, true],
  ["Linux", LINUX_UA, false],
  ["Windows", WINDOWS_UA, false],
] as const)("KEY_BRIDGE_JS terminal focus on %s", (_platform, ua, mac) => {
  afterEach(() => {
    document.body.innerHTML = "";
  });

  function focusSurface(surface: "terminal" | "editor" | "inactive terminal"): void {
    const root = document.createElement("div");
    root.className = surface === "editor" ? "editor" : "terminal-tab";
    if (surface === "terminal") root.classList.add("active");
    const input = document.createElement("textarea");
    root.append(input);
    document.body.append(root);
    input.focus();
    expect(document.activeElement).toBe(input);
  }

  describe.each([
    ["[", "BracketLeft", "{", "app.pane.prev", "app.tab.prev"],
    ["]", "BracketRight", "}", "app.pane.next", "app.tab.next"],
    ["/", "Slash", "?", "app.pane.splitRight", "app.pane.splitDown"],
  ] as const)("%s", (key, code, shiftedKey, command, shiftedCommand) => {
    test("Ctrl stays with a focused terminal", () => {
      focusSurface("terminal");
      expect(pressKeyBridge({ key, code, ctrlKey: true }, ua)).toEqual({
        commands: [], ipc: [], prevented: false,
      });
    });

    if (!mac) {
      // Off macOS pane navigation and the splits are the page's Alt+[ /
      // Alt+] and Ctrl+Alt+/ / Ctrl+Alt+?, so these arms claim neither
      // modifier form, whatever has focus.
      test.each(["terminal", "editor", "inactive terminal"] as const)(
        "neither modifier is claimed with focus in an %s",
        (surface) => {
          focusSurface(surface);
          for (const modifier of [{ ctrlKey: true }, CMD]) {
            expect(pressKeyBridge({ key, code, ...modifier }, ua)).toEqual({
              commands: [], ipc: [], prevented: false,
            });
          }
        },
      );
    } else {
      test("Command keeps its command with a focused terminal", () => {
        focusSurface("terminal");
        expect(pressKeyBridge({ key, code, metaKey: true }, ua)).toEqual({
          commands: [command], ipc: [], prevented: true,
        });
      });

      test.each(["editor", "inactive terminal"] as const)(
        "both modifiers keep their command with focus in an %s",
        (surface) => {
          focusSurface(surface);
          for (const modifier of [{ ctrlKey: true }, CMD]) {
            expect(pressKeyBridge({ key, code, ...modifier }, ua)).toEqual({
              commands: [command], ipc: [], prevented: true,
            });
          }
        },
      );
    }

    if (!mac && key === "/") {
      test("shifted forms are left to the page", () => {
        focusSurface("terminal");
        for (const modifier of [{ ctrlKey: true }, CMD]) {
          expect(pressKeyBridge({ key: shiftedKey, code, shiftKey: true, ...modifier }, ua)).toEqual({
            commands: [], ipc: [], prevented: false,
          });
        }
      });

      test("Ctrl+Alt forms are left to the page", () => {
        focusSurface("terminal");
        for (const init of [{ key }, { key: shiftedKey, shiftKey: true }]) {
          expect(pressKeyBridge({ ...init, code, ctrlKey: true, altKey: true }, ua)).toEqual({
            commands: [], ipc: [], prevented: false,
          });
        }
      });
    } else {
      test("shifted forms keep their command with a focused terminal", () => {
        focusSurface("terminal");
        for (const modifier of [{ ctrlKey: true }, CMD]) {
          expect(pressKeyBridge({ key: shiftedKey, code, shiftKey: true, ...modifier }, ua)).toEqual({
            commands: [shiftedCommand], ipc: [], prevented: true,
          });
        }
      });
    }

    test("Alt alone is left to the page", () => {
      focusSurface("terminal");
      expect(pressKeyBridge({ key, code, altKey: true }, ua)).toEqual({
        commands: [], ipc: [], prevented: false,
      });
    });
  });
});

describe.each(["terminal", "editor"] as const)("KEY_BRIDGE_JS Quit with %s focus", (surface) => {
  beforeEach(() => {
    const root = document.createElement("div");
    root.className = surface === "terminal" ? "terminal-tab active" : "editor";
    const input = document.createElement("textarea");
    root.append(input);
    document.body.append(root);
    input.focus();
    expect(document.activeElement).toBe(input);
  });

  afterEach(() => {
    document.body.innerHTML = "";
  });

  test("macOS Ctrl+Q stays with the page", () => {
    expect(pressKeyBridge({ key: "q", code: "KeyQ", ctrlKey: true }, MAC_UA)).toEqual({
      commands: [], ipc: [], prevented: false,
    });
  });

  test("macOS Command+Q stays with the menubar", () => {
    expect(pressKeyBridge({ key: "q", code: "KeyQ", metaKey: true }, MAC_UA)).toEqual({
      commands: [], ipc: [], prevented: false,
    });
  });

  test.each([["Linux", LINUX_UA], ["Windows", WINDOWS_UA]])("%s Ctrl+Q requests Quit", (_platform, ua) => {
    expect(pressKeyBridge({ key: "q", code: "KeyQ", ctrlKey: true }, ua)).toEqual({
      commands: [], ipc: ["request_app_quit"], prevented: true,
    });
  });
});

describe("KEY_BRIDGE_JS follows the layout's symbols", () => {
  test.each<[string, KeyInit, Partial<BridgeOutcome>]>([
    ["US Cmd+/ splits right", { key: "/", code: "Slash" }, { commands: ["app.pane.splitRight"] }],
    [
      "US Cmd+Shift+/ types ? and splits down",
      { key: "?", code: "Slash", shiftKey: true },
      { commands: ["app.pane.splitDown"] },
    ],
    ["US Cmd+[ is the previous pane", { key: "[", code: "BracketLeft" }, { commands: ["app.pane.prev"] }],
    [
      "US Cmd+Shift+[ types { and is the previous tab",
      { key: "{", code: "BracketLeft", shiftKey: true },
      { commands: ["app.tab.prev"] },
    ],
    ["US Cmd+= zooms in", { key: "=", code: "Equal" }, { ipc: ["zoom_in"] }],
    ["US Cmd+1 jumps to the first tab", { key: "1", code: "Digit1" }, { commands: ["app.tab.jump:0"] }],
    [
      "Dvorak / on BracketLeft splits right",
      { key: "/", code: "BracketLeft" },
      { commands: ["app.pane.splitRight"] },
    ],
    [
      "Dvorak [ on Minus is the previous pane, not zoom out",
      { key: "[", code: "Minus" },
      { commands: ["app.pane.prev"], ipc: [] },
    ],
    [
      "Dvorak { on Shift+Minus is the previous tab",
      { key: "{", code: "Minus", shiftKey: true },
      { commands: ["app.tab.prev"] },
    ],
    [
      "Dvorak = on BracketRight zooms in, not the next pane",
      { key: "=", code: "BracketRight" },
      { commands: [], ipc: ["zoom_in"] },
    ],
    [
      "QWERTZ - on Slash zooms out, not split right",
      { key: "-", code: "Slash" },
      { commands: [], ipc: ["zoom_out"] },
    ],
    [
      "QWERTZ + on BracketRight zooms in, not the next pane",
      { key: "+", code: "BracketRight" },
      { commands: [], ipc: ["zoom_in"] },
    ],
    [
      "AZERTY shifted / on Period takes the explicit Shift and splits down",
      { key: "/", code: "Period", shiftKey: true },
      { commands: ["app.pane.splitDown"] },
    ],
    [
      "AZERTY & on Digit1 keeps the digit position",
      { key: "&", code: "Digit1" },
      { commands: ["app.tab.jump:0"] },
    ],
    [
      "AZERTY dead ^ on BracketLeft is not a chord",
      { key: "Dead", code: "BracketLeft" },
      { commands: [], ipc: [], prevented: false },
    ],
    [
      "Colemak T on KeyF opens a terminal",
      { key: "t", code: "KeyF" },
      { commands: ["app.terminal.toggle"] },
    ],
    [
      "Colemak G on KeyT is find next, not a terminal",
      { key: "g", code: "KeyT" },
      { commands: ["app.find.next"] },
    ],
    [
      "an IME composition is not a chord",
      { key: "w", code: "KeyW", isComposing: true },
      { commands: [], ipc: [], prevented: false },
    ],
    ["numpad + zooms in by position", { key: "+", code: "NumpadAdd" }, { ipc: ["zoom_in"] }],
    [
      "numpad 0 resets zoom with Num Lock off",
      { key: "Insert", code: "Numpad0" },
      { ipc: ["zoom_reset"] },
    ],
  ])("macOS: %s", (_name, init, expected) => {
    const outcome = pressKeyBridge({ ...CMD, ...init }, true);
    expect(outcome).toMatchObject(expected);
  });

  test("macOS Cmd+Option+I opens DevTools when Option makes I a dead key", () => {
    const outcome = pressKeyBridge({ key: "Dead", code: "KeyI", metaKey: true, altKey: true }, true);
    expect(outcome.ipc).toEqual(["open_devtools"]);
  });

  test("macOS Option reported as AltGraph still opens DevTools", () => {
    const outcome = pressKeyBridge(
      { key: "Dead", code: "KeyI", metaKey: true, altKey: true, altGraph: true },
      true,
    );
    expect(outcome.ipc).toEqual(["open_devtools"]);
  });

  test("Linux Ctrl+AltGr+8 typing [ is character entry, not tab 8", () => {
    const outcome = pressKeyBridge(
      { key: "[", code: "Digit8", ctrlKey: true, altGraph: true },
      false,
    );
    expect(outcome).toEqual({ commands: [], ipc: [], prevented: false });
  });

  test("Windows AltGr+W typing å does not close the window", () => {
    const outcome = pressKeyBridge(
      { key: "å", code: "KeyW", ctrlKey: true, altKey: true, altGraph: true },
      false,
    );
    expect(outcome).toEqual({ commands: [], ipc: [], prevented: false });
  });

  // Windows reports AltGr as Ctrl+Alt; a keydown flagged AltGraph whose key is
  // still the plain letter typed nothing, so it is the close-window chord.
  test("Windows Ctrl+Alt+W flagged AltGraph that typed nothing closes the window", () => {
    const outcome = pressKeyBridge(
      { key: "w", code: "KeyW", ctrlKey: true, altKey: true, altGraph: true },
      WINDOWS_UA,
    );
    expect(outcome.commands).toEqual(["app.window.close"]);
  });

  test("Linux Ctrl+Alt+W still closes the window", () => {
    const outcome = pressKeyBridge({ key: "w", code: "KeyW", ctrlKey: true, altKey: true }, false);
    expect(outcome.commands).toEqual(["app.window.close"]);
  });
});

/// US-QWERTY positions of the symbols a chord can name, and each one's
/// shifted glyph there.
const US_POSITION: Readonly<Record<string, string>> = {
  "`": "Backquote",
  "[": "BracketLeft",
  "]": "BracketRight",
  ",": "Comma",
  "=": "Equal",
  "-": "Minus",
  ".": "Period",
  ";": "Semicolon",
  "/": "Slash",
};
const US_SHIFTED: Readonly<Record<string, string>> = {
  "`": "~",
  "[": "{",
  "]": "}",
  ",": "<",
  "=": "+",
  "-": "_",
  ".": ">",
  ";": ":",
  "/": "?",
};

/// The US-QWERTY keydown naming the same symbol as `v`, or null when the
/// vector names no position-bearing symbol (named keys, other characters,
/// refused keys) or already is a US keydown (macOS Option).
function usEquivalent(v: KeyVector): KeyInit | null {
  const id = v.key;
  if (id === null || (v.mac && v.event.altKey)) return null;
  const mods = { shiftKey: v.event.shiftKey, altKey: v.event.altKey, ctrlKey: v.event.ctrlKey };
  if (/^[A-Z]$/.test(id)) {
    return { ...mods, key: v.event.shiftKey ? id : id.toLowerCase(), code: `Key${id}` };
  }
  if (/^[0-9]$/.test(id)) return { ...mods, key: id, code: `Digit${id}` };
  const code = US_POSITION[id];
  if (!code) return null;
  if (v.shifted) return { ...mods, shiftKey: true, key: US_SHIFTED[id], code };
  return { ...mods, key: id, code };
}

describe("KEY_BRIDGE_JS matches a layout's key to the US key naming the same symbol", () => {
  const cases = KEY_VECTORS.flatMap((v) => {
    const us = usEquivalent(v);
    if (!us) return [];
    const platforms = v.mac ? [true] : [false, true];
    return platforms.map((mac) => [`${v.name} (${mac ? "macOS" : "Linux"})`, v, us, mac] as const);
  });

  test("the differential covers keys the bridge claims", () => {
    // A bridge that claimed nothing would pass the comparison below; this
    // keeps it honest by requiring real dispatches among the cases.
    const claimed = cases.filter(([, , us, mac]) => {
      const mod = mac ? CMD : { ctrlKey: true };
      const outcome = pressKeyBridge({ ...us, ...mod }, mac);
      return outcome.commands.length + outcome.ipc.length > 0;
    });
    expect(claimed.length).toBeGreaterThanOrEqual(10);
  });

  test.each(cases)("%s", (_name, v, us, mac) => {
    const mod = mac ? CMD : { ctrlKey: true };
    const typed = pressKeyBridge({ ...v.event, ...mod }, mac);
    const reference = pressKeyBridge({ ...us, ...mod }, mac);
    expect(typed).toEqual(reference);
  });

  test.each(KEY_VECTORS.filter((v) => v.key === null).map((v) => [v.name, v] as const))(
    "a refused keydown claims nothing: %s",
    (_name, v) => {
      const mac = v.mac ?? false;
      const mod = mac ? CMD : { ctrlKey: true };
      expect(pressKeyBridge({ ...v.event, ...mod }, mac)).toEqual({
        commands: [],
        ipc: [],
        prevented: false,
      });
    },
  );
});

/// Run the launcher panel's bridge on a fresh host and press one key.
function pressReloadBridge(
  init: KeyInit,
  userAgent = MAC_UA,
  withBridge = true,
  menuChords = false,
): {
  reloads: number;
  toggles: number;
  ipc: string[];
  prevented: boolean;
} {
  let reloads = 0;
  let toggles = 0;
  const ipc: string[] = [];
  const listeners: Array<(e: KeyboardEvent) => void> = [];
  const host = {
    addEventListener: (type: string, fn: (e: KeyboardEvent) => void) => {
      if (type === "keydown") listeners.push(fn);
    },
    __TAURI__: {
      core: {
        invoke: (cmd: string) => {
          ipc.push(cmd);
          if (cmd === "reload_window") reloads += 1;
          if (cmd === "toggle_launcher_panel") toggles += 1;
          return Promise.resolve();
        },
      },
    },
    location: { reload: () => (reloads += 1) },
  };
  if (!withBridge) Reflect.deleteProperty(host, "__TAURI__");
  // chan-desktop's word that the window wears no menubar while its launcher
  // shows, set after the bridge runs, as the desktop evaluates it.
  new Function("window", "navigator", RELOAD_BRIDGE)(host, { userAgent });
  if (menuChords) Object.assign(host, { __chanLauncherMenuChords: true });
  const event = keydown(init);
  for (const fn of listeners) fn(event);
  return { reloads, toggles, ipc, prevented: event.defaultPrevented };
}

describe.each([
  ["macOS", MAC_UA, { metaKey: true }],
  ["Linux", LINUX_UA, { ctrlKey: true }],
  ["Windows", WINDOWS_UA, { ctrlKey: true }],
] as const)("launcher zoom on %s", (_platform, userAgent, modifier) => {
  test.each<[string, KeyInit, string]>([
    ["equals", { key: "=", code: "Equal" }, "zoom_in"],
    ["plus", { key: "+", code: "Equal", shiftKey: true }, "zoom_in"],
    ["minus", { key: "-", code: "Minus" }, "zoom_out"],
    ["shifted minus", { key: "_", code: "Minus", shiftKey: true }, "zoom_out"],
    ["zero", { key: "0", code: "Digit0" }, "zoom_reset"],
    ["AZERTY zero", { key: "à", code: "Digit0" }, "zoom_reset"],
    ["Dvorak equals", { key: "=", code: "BracketRight" }, "zoom_in"],
    ["QWERTZ plus", { key: "+", code: "BracketRight" }, "zoom_in"],
    ["QWERTZ minus", { key: "-", code: "Slash" }, "zoom_out"],
    ["numpad plus", { key: "+", code: "NumpadAdd" }, "zoom_in"],
    ["numpad minus", { key: "-", code: "NumpadSubtract" }, "zoom_out"],
    ["numpad zero with Num Lock off", { key: "Insert", code: "Numpad0" }, "zoom_reset"],
  ])("%s matches workspace zoom", (_name, key, command) => {
    const event = { ...key, ...modifier };
    const outcome = pressReloadBridge(event, userAgent);
    expect(outcome.ipc).toEqual([command]);
    expect(outcome.prevented).toBe(true);
    expect(outcome.ipc).toEqual(pressKeyBridge(event, userAgent).ipc);
  });

  test("leaves plain typing, composition, Alt chords and missing bridges alone", () => {
    for (const event of [
      { key: "=", code: "Equal" },
      { key: "+", code: "Equal", ...modifier, isComposing: true },
      { key: "Process", code: "NumpadAdd", ...modifier },
      { key: "=", code: "Equal", ...modifier, altKey: true },
      { key: "[", code: "Minus", ...modifier },
    ]) {
      const outcome = pressReloadBridge(event, userAgent);
      expect(outcome.ipc).toEqual([]);
      expect(outcome.prevented).toBe(false);
    }
    const unavailable = pressReloadBridge({ key: "+", code: "Equal", ...modifier }, userAgent, false);
    expect(unavailable.ipc).toEqual([]);
    expect(unavailable.prevented).toBe(false);
  });
});

test.each([LINUX_UA, WINDOWS_UA])("launcher zoom leaves AltGr text on %s alone", (userAgent) => {
  const outcome = pressReloadBridge({ key: "+", code: "BracketRight", ctrlKey: true, altGraph: true }, userAgent);
  expect(outcome.ipc).toEqual([]);
  expect(outcome.prevented).toBe(false);
});

describe("the launcher reload bridge follows the layout's R", () => {
  test.each<[string, KeyInit, number]>([
    ["US Cmd+R", { key: "r", code: "KeyR", metaKey: true }, 1],
    ["Caps Lock Ctrl+R", { key: "R", code: "KeyR", ctrlKey: true }, 1],
    ["Colemak R on KeyS", { key: "r", code: "KeyS", metaKey: true }, 1],
    ["Dvorak R on KeyO", { key: "r", code: "KeyO", ctrlKey: true }, 1],
    ["Colemak P on KeyR", { key: "p", code: "KeyR", metaKey: true }, 0],
    ["Cmd+Shift+R", { key: "R", code: "KeyR", metaKey: true, shiftKey: true }, 0],
    ["Cmd+Option+R", { key: "®", code: "KeyR", metaKey: true, altKey: true }, 0],
    ["R without a modifier", { key: "r", code: "KeyR" }, 0],
  ])("%s", (_name, init, reloads) => {
    const outcome = pressReloadBridge(init);
    expect(outcome.reloads).toBe(reloads);
    expect(outcome.toggles).toBe(0);
    expect(outcome.prevented).toBe(reloads > 0);
  });
});

// The panel's toggle chord is the Ctrl+Shift form alone: Cmd+Shift+P is left
// to the page, since on macOS the menubar's Cmd+P accelerator toggles before
// any page sees a key, and bare Ctrl+P is a shell chord elsewhere.
describe("the launcher bridge's toggle follows the layout's P", () => {
  test.each<[string, KeyInit, number]>([
    ["US Ctrl+Shift+P", { key: "P", code: "KeyP", ctrlKey: true, shiftKey: true }, 1],
    ["Dvorak P on KeyR", { key: "P", code: "KeyR", ctrlKey: true, shiftKey: true }, 1],
    ["Cmd+Shift+P", { key: "P", code: "KeyP", metaKey: true, shiftKey: true }, 0],
    ["Ctrl+P", { key: "p", code: "KeyP", ctrlKey: true }, 0],
    ["Ctrl+Alt+Shift+P", { key: "P", code: "KeyP", ctrlKey: true, altKey: true, shiftKey: true }, 0],
    ["Colemak R on KeyP, Ctrl+Shift", { key: "R", code: "KeyP", ctrlKey: true, shiftKey: true }, 0],
  ])("%s", (_name, init, toggles) => {
    const outcome = pressReloadBridge(init);
    expect(outcome.toggles).toBe(toggles);
    expect(outcome.reloads).toBe(0);
    expect(outcome.prevented).toBe(toggles > 0);
  });
});

// Where the window wears no menubar while its launcher shows (Windows, with
// the tabs in the title bar), the desktop sets __chanLauncherMenuChords and
// the bridge carries the three chords only that menubar serves on the
// Computers screen, each naming the menu item it runs. Everywhere else the
// menubar's accelerators serve them and the bridge leaves them alone.
describe("the launcher bridge carries the menubar's chords where the window wears none", () => {
  test.each<[string, KeyInit, string]>([
    ["Ctrl+Shift+T", { key: "T", code: "KeyT", ctrlKey: true, shiftKey: true }, "app-new-terminal"],
    ["Dvorak T on KeyK, Ctrl+Shift", { key: "T", code: "KeyK", ctrlKey: true, shiftKey: true }, "app-new-terminal"],
    ["Ctrl+Alt+W", { key: "w", code: "KeyW", ctrlKey: true, altKey: true }, "app-close-window"],
    [
      "Ctrl+Alt+W through an AltGr that types nothing",
      { key: "w", code: "KeyW", ctrlKey: true, altKey: true, altGraph: true },
      "app-close-window",
    ],
    ["Ctrl+Q", { key: "q", code: "KeyQ", ctrlKey: true }, "chan-quit"],
    ["Caps Lock Ctrl+Q", { key: "Q", code: "KeyQ", ctrlKey: true }, "chan-quit"],
  ])("%s runs its menu item", (_name, init, item) => {
    const outcome = pressReloadBridge(init, WINDOWS_UA, true, true);
    expect(outcome.ipc).toEqual([item]);
    expect(outcome.prevented).toBe(true);
    expect(outcome.reloads + outcome.toggles).toBe(0);
  });

  test.each<[string, KeyInit]>([
    ["Ctrl+T", { key: "t", code: "KeyT", ctrlKey: true }],
    ["Ctrl+Alt+Shift+T", { key: "T", code: "KeyT", ctrlKey: true, altKey: true, shiftKey: true }],
    ["Ctrl+W", { key: "w", code: "KeyW", ctrlKey: true }],
    ["Ctrl+Shift+W", { key: "W", code: "KeyW", ctrlKey: true, shiftKey: true }],
    ["Ctrl+Shift+Q", { key: "Q", code: "KeyQ", ctrlKey: true, shiftKey: true }],
    ["Ctrl+Alt+Q", { key: "q", code: "KeyQ", ctrlKey: true, altKey: true }],
    ["Cmd+Q", { key: "q", code: "KeyQ", metaKey: true }],
    ["Cmd+Ctrl+Q", { key: "q", code: "KeyQ", metaKey: true, ctrlKey: true }],
    ["AltGr+W typing a letter", { key: "\u0142", code: "KeyW", ctrlKey: true, altKey: true, altGraph: true }],
    ["Colemak F on KeyT, Ctrl+Shift", { key: "F", code: "KeyT", ctrlKey: true, shiftKey: true }],
    ["a held Ctrl+Q", { key: "q", code: "KeyQ", ctrlKey: true, repeat: true }],
    ["a composing Ctrl+Q", { key: "q", code: "KeyQ", ctrlKey: true, isComposing: true }],
    ["Q alone", { key: "q", code: "KeyQ" }],
  ])("%s is no menu chord", (_name, init) => {
    const outcome = pressReloadBridge(init, WINDOWS_UA, true, true);
    expect(outcome.ipc).toEqual([]);
    expect(outcome.prevented).toBe(false);
  });

  test.each([
    ["macOS", MAC_UA],
    ["Linux", LINUX_UA],
    ["Windows", WINDOWS_UA],
  ])("a window wearing its menubar leaves the chords to it on %s", (_platform, userAgent) => {
    for (const init of [
      { key: "T", code: "KeyT", ctrlKey: true, shiftKey: true },
      { key: "w", code: "KeyW", ctrlKey: true, altKey: true },
      { key: "q", code: "KeyQ", ctrlKey: true },
    ]) {
      const outcome = pressReloadBridge(init, userAgent);
      expect(outcome.ipc).toEqual([]);
      expect(outcome.prevented).toBe(false);
    }
  });

  test("the bridge's own chords stay as they are", () => {
    const toggle = pressReloadBridge(
      { key: "P", code: "KeyP", ctrlKey: true, shiftKey: true },
      WINDOWS_UA,
      true,
      true,
    );
    expect(toggle.toggles).toBe(1);
    const reload = pressReloadBridge({ key: "r", code: "KeyR", ctrlKey: true }, WINDOWS_UA, true, true);
    expect(reload.reloads).toBe(1);
  });
});

describe("the connecting page's close keys follow the layout", () => {
  let closes: string[];
  let listeners: Array<(e: KeyboardEvent) => void>;

  beforeEach(() => {
    vi.useFakeTimers();
    const body = CONNECTING_HTML.match(/<body[^>]*>([\s\S]*)<\/body>/)![1];
    document.body.innerHTML = body.replace(/<script[\s\S]*?<\/script>/g, "");
    closes = [];
    listeners = [];
    const host = {
      addEventListener: (type: string, fn: (e: KeyboardEvent) => void) => {
        if (type === "keydown") listeners.push(fn);
      },
      __TAURI__: {
        core: {
          invoke: (cmd: string) => {
            // The probe never answers, so the retry loop stays parked on its
            // first attempt for the whole test.
            if (cmd === "probe_url") return new Promise(() => {});
            closes.push(cmd);
            return Promise.resolve();
          },
        },
      },
      __CHAN_CONNECTING__: { url: "http://127.0.0.1:4000/", target: "http://127.0.0.1:4000/" },
    };
    new Function("window", "location", CONNECTING_JS)(host, { search: "" });
  });

  afterEach(() => {
    vi.useRealTimers();
    document.body.innerHTML = "";
  });

  function press(init: KeyInit): boolean {
    const event = keydown(init);
    for (const fn of listeners) fn(event);
    return event.defaultPrevented;
  }

  test.each<[string, KeyInit, boolean]>([
    ["US Ctrl+W", { key: "w", code: "KeyW", ctrlKey: true }, true],
    ["Dvorak W on Comma", { key: "w", code: "Comma", ctrlKey: true }, true],
    ["Dvorak , on KeyW", { key: ",", code: "KeyW", ctrlKey: true }, false],
    ["US Ctrl+D", { key: "d", code: "KeyD", ctrlKey: true }, true],
    ["Dvorak D on KeyH", { key: "d", code: "KeyH", ctrlKey: true }, true],
    ["Dvorak E on KeyD", { key: "e", code: "KeyD", ctrlKey: true }, false],
    ["Caps Lock Cmd+W", { key: "W", code: "KeyW", metaKey: true }, true],
    ["W without a modifier", { key: "w", code: "KeyW" }, false],
  ])("%s", (_name, init, closesWindow) => {
    expect(press(init)).toBe(closesWindow);
    expect(closes).toEqual(closesWindow ? ["request_close_window"] : []);
  });
});

const IPAD_DESKTOP_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
const IPAD_MOBILE_UA =
  "Mozilla/5.0 (iPad; CPU OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148";
const ANDROID_UA =
  "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Mobile Safari/537.36";

function pressMobileBridge(
  init: KeyInit,
  userAgent: string,
  opts: Omit<BridgeHostOptions, "mobile"> = {},
): BridgeOutcome {
  const { commands, ipc, prevented } = runBridgeOnHost(init, userAgent, { ...opts, mobile: true });
  return { commands, ipc, prevented };
}

function extractMobileKeyBridgeScript(): string {
  const match = MOBILE_BOOT_RS.match(
    /const MOBILE_KEY_BRIDGE_JS:\s*&str\s*=\s*concat!\(\s*("(?:[^"\\]|\\.)*")\s*,\s*include_str!\("([^"]+)"\)\s*,?\s*\);/,
  );
  expect(
    match,
    "mobile/common/src/boot.rs must define MOBILE_KEY_BRIDGE_JS via concat! + include_str!",
  ).not.toBeNull();
  const prefix = JSON.parse(match![1]) as string;
  expect(match![2], "MOBILE_KEY_BRIDGE_JS must include desktop/src-tauri/src/key_bridge.js").toBe(
    "../../../desktop/src-tauri/src/key_bridge.js",
  );
  return prefix + KEY_BRIDGE;
}

describe("mobile key bridge red-at-base proofs (boot prefix linkage, IPC isolation, KeyH, idempotency, subframe)", () => {
  test("macOS desktop leaves Cmd+P to the menubar", () => {
    expect(pressKeyBridge({ key: "p", code: "KeyP", metaKey: true }, MAC_UA)).toEqual({
      commands: [], ipc: [], prevented: false,
    });
  });

  test("desktop control on the same host records zoom_in and reload_window IPC", () => {
    const zoom = runBridgeOnHost({ key: "=", code: "Equal", metaKey: true }, MAC_UA, { mobile: false });
    expect(zoom).toMatchObject({ commands: [], ipc: ["zoom_in"], prevented: true });
    const reload = runBridgeOnHost({ key: "r", code: "KeyR", metaKey: true }, MAC_UA, { mobile: false });
    expect(reload).toMatchObject({ commands: [], ipc: ["reload_window"], prevented: true });
  });

  test("boot.rs MOBILE_KEY_BRIDGE_JS prefix links cleanly to key_bridge.js without manual mode flags", () => {
    const shippedScript = extractMobileKeyBridgeScript();
    const split = runBridgeOnHost({ key: "/", code: "Slash", metaKey: true }, IPAD_DESKTOP_UA, {
      script: shippedScript,
    });
    expect(split).toMatchObject({ commands: ["app.pane.splitRight"], ipc: [], prevented: true });

    const reload = runBridgeOnHost({ key: "r", code: "KeyR", metaKey: true }, IPAD_DESKTOP_UA, {
      script: shippedScript,
    });
    expect(reload).toMatchObject({ commands: ["app.window.reload"], ipc: [], prevented: true });

    const zoom = runBridgeOnHost({ key: "=", code: "Equal", metaKey: true }, IPAD_DESKTOP_UA, {
      script: shippedScript,
    });
    expect(zoom).toMatchObject({ commands: [], ipc: [], prevented: false });

    const closeWindow = runBridgeOnHost(
      { key: "W", code: "KeyW", metaKey: true, shiftKey: true },
      IPAD_DESKTOP_UA,
      { script: shippedScript },
    );
    expect(closeWindow).toMatchObject({ commands: [], ipc: [], prevented: false });

    const hideWindow = runBridgeOnHost(
      { key: "H", code: "KeyH", metaKey: true, shiftKey: true },
      IPAD_DESKTOP_UA,
      { script: shippedScript },
    );
    expect(hideWindow).toMatchObject({ commands: [], ipc: [], prevented: true });
  });

  describe.each([
    ["iPadOS desktop UA", IPAD_DESKTOP_UA],
    ["iPadOS mobile UA", IPAD_MOBILE_UA],
  ] as const)("iPadOS IPC isolation and single-webview semantics (%s)", (_label, ua) => {
    test("Cmd+R dispatches app.window.reload with zero bridge IPC", () => {
      expect(pressMobileBridge({ key: "r", code: "KeyR", metaKey: true }, ua)).toEqual({
        commands: ["app.window.reload"],
        ipc: [],
        prevented: true,
      });
    });

    test.each<[string, KeyInit]>([
      ["Cmd+Opt+I (open_devtools)", { key: "i", code: "KeyI", metaKey: true, altKey: true }],
      ["Ctrl+Alt+I (open_devtools)", { key: "i", code: "KeyI", ctrlKey: true, altKey: true }],
      ["Cmd+= (zoom_in)", { key: "=", code: "Equal", metaKey: true }],
      ["Cmd++ (zoom_in)", { key: "+", code: "Equal", metaKey: true, shiftKey: true }],
      ["Cmd+- (zoom_out)", { key: "-", code: "Minus", metaKey: true }],
      ["Cmd+0 (zoom_reset)", { key: "0", code: "Digit0", metaKey: true }],
      ["Cmd+NumpadAdd (zoom_in)", { key: "+", code: "NumpadAdd", metaKey: true }],
      ["Cmd+NumpadSubtract (zoom_out)", { key: "-", code: "NumpadSubtract", metaKey: true }],
      ["Cmd+Numpad0 (zoom_reset)", { key: "0", code: "Numpad0", metaKey: true }],
      ["Ctrl+Shift+N (open_new_window)", { key: "N", code: "KeyN", ctrlKey: true, shiftKey: true }],
      ["Cmd+Ctrl+P", { key: "p", code: "KeyP", metaKey: true, ctrlKey: true }],
      ["Cmd+Shift+W (app.window.close)", { key: "W", code: "KeyW", metaKey: true, shiftKey: true }],
      ["Ctrl+Alt+W (app.window.close)", { key: "w", code: "KeyW", ctrlKey: true, altKey: true }],
      ["Ctrl+Shift+H on mac UA (not mac hide chord)", { key: "H", code: "KeyH", ctrlKey: true, shiftKey: true }],
    ])("%s is a clean pass-through with zero IPC", (_name, init) => {
      expect(pressMobileBridge(init, ua)).toEqual({ commands: [], ipc: [], prevented: false });
    });

    test("Cmd+Shift+H is absorbed in capture phase with zero IPC so SPA cannot invoke hide_window_from_close_confirm", () => {
      expect(pressMobileBridge({ key: "H", code: "KeyH", metaKey: true, shiftKey: true }, ua)).toEqual({
        commands: [],
        ipc: [],
        prevented: true,
      });
    });

    test("Cmd+W invokes zero IPC even on a /connecting.html path", () => {
      const outcome = pressMobileBridge(
        { key: "w", code: "KeyW", metaKey: true },
        ua,
        { pathname: "/connecting.html" },
      );
      expect(outcome.ipc).toEqual([]);
    });
  });

  describe("Android off-mac IPC isolation and pass-through", () => {
    test("Ctrl+Shift+R dispatches app.window.reload with zero bridge IPC", () => {
      expect(pressMobileBridge({ key: "R", code: "KeyR", ctrlKey: true, shiftKey: true }, ANDROID_UA)).toEqual({
        commands: ["app.window.reload"],
        ipc: [],
        prevented: true,
      });
    });

    test("Ctrl+Shift+W still closes the active tab on Android", () => {
      expect(pressMobileBridge({ key: "W", code: "KeyW", ctrlKey: true, shiftKey: true }, ANDROID_UA)).toEqual({
        commands: ["app.tab.close"],
        ipc: [],
        prevented: true,
      });
    });

    test.each<[string, KeyInit]>([
      ["Ctrl+Q (shell XON pass-through)", { key: "q", code: "KeyQ", ctrlKey: true }],
      ["Ctrl+Shift+N (open_new_window)", { key: "N", code: "KeyN", ctrlKey: true, shiftKey: true }],
      ["Meta+Shift+P", { key: "P", code: "KeyP", metaKey: true, shiftKey: true }],
      ["Ctrl+Alt+I (open_devtools)", { key: "i", code: "KeyI", ctrlKey: true, altKey: true }],
      ["Ctrl+= (zoom_in)", { key: "=", code: "Equal", ctrlKey: true }],
      ["Ctrl+- (zoom_out)", { key: "-", code: "Minus", ctrlKey: true }],
      ["Ctrl+0 (zoom_reset)", { key: "0", code: "Digit0", ctrlKey: true }],
      ["Ctrl+NumpadAdd (zoom_in)", { key: "+", code: "NumpadAdd", ctrlKey: true }],
      ["Ctrl+NumpadSubtract (zoom_out)", { key: "-", code: "NumpadSubtract", ctrlKey: true }],
      ["Ctrl+Numpad0 (zoom_reset)", { key: "0", code: "Numpad0", ctrlKey: true }],
      ["Ctrl+Alt+W (app.window.close)", { key: "w", code: "KeyW", ctrlKey: true, altKey: true }],
      ["Meta+Shift+H on Android (not off-mac hide chord)", { key: "H", code: "KeyH", metaKey: true, shiftKey: true }],
    ])("%s passes through with prevented: false and zero IPC", (_name, init) => {
      expect(pressMobileBridge(init, ANDROID_UA)).toEqual({
        commands: [],
        ipc: [],
        prevented: false,
      });
    });

    test("Ctrl+Shift+H is absorbed in capture phase with zero IPC on Android", () => {
      expect(pressMobileBridge({ key: "H", code: "KeyH", ctrlKey: true, shiftKey: true }, ANDROID_UA)).toEqual({
        commands: [],
        ipc: [],
        prevented: true,
      });
    });

    test("Ctrl+Shift+T invokes zero IPC even if __CHAN_WINDOW_KIND__ is set to control", () => {
      const outcome = pressMobileBridge(
        { key: "T", code: "KeyT", ctrlKey: true, shiftKey: true },
        ANDROID_UA,
        { windowKind: "control" },
      );
      expect(outcome.ipc).toEqual([]);
    });
  });

  describe("idempotency guard prevents duplicate listener attachment", () => {
    test("evaluating mobile bridge twice on the same window attaches one listener and fires once", () => {
      const outcome = runBridgeOnHost({ key: "/", code: "Slash", metaKey: true }, IPAD_DESKTOP_UA, {
        mobile: true,
        evalCount: 2,
      });
      expect(outcome.listenerCount).toBe(1);
      expect(outcome.commands).toEqual(["app.pane.splitRight"]);
      expect(outcome.ipc).toEqual([]);
    });

    test("evaluating desktop bridge twice on the same window attaches one listener and fires once", () => {
      const outcome = runBridgeOnHost({ key: "/", code: "Slash", metaKey: true }, MAC_UA, {
        mobile: false,
        evalCount: 2,
      });
      expect(outcome.listenerCount).toBe(1);
      expect(outcome.commands).toEqual(["app.pane.splitRight"]);
    });
  });

  describe("subframe guard is scoped to mobile mode only", () => {
    test("mobile bridge does not attach inside a subframe (window !== window.top)", () => {
      const outcome = runBridgeOnHost({ key: "/", code: "Slash", metaKey: true }, IPAD_DESKTOP_UA, {
        mobile: true,
        top: {},
      });
      expect(outcome.listenerCount).toBe(0);
      expect(outcome.commands).toEqual([]);
      expect(outcome.prevented).toBe(false);
    });

    test("mobile bridge catches SecurityError from cross-origin window.top and does not attach", () => {
      const outcome = runBridgeOnHost({ key: "/", code: "Slash", metaKey: true }, ANDROID_UA, {
        mobile: true,
        throwOnTop: true,
      });
      expect(outcome.listenerCount).toBe(0);
      expect(outcome.commands).toEqual([]);
      expect(outcome.prevented).toBe(false);
    });

    test("desktop bridge keeps attaching inside a subframe so Windows WebView2 iframe behavior is unchanged", () => {
      const outcome = runBridgeOnHost(
        { key: "W", code: "KeyW", ctrlKey: true, shiftKey: true },
        WINDOWS_UA,
        { mobile: false, top: {} },
      );
      expect(outcome.listenerCount).toBe(1);
      expect(outcome.commands).toEqual(["app.tab.close"]);
      expect(outcome.prevented).toBe(true);
    });
  });

  describe("real window capture propagation for mobile modal keyboard ownership and desktop isolation", () => {
    const installed: Array<[string, EventListenerOrEventListenerObject, boolean]> = [];
    const invokedIpc: string[] = [];
    let hadTauri = false;
    let prevTauri: unknown;

    function installOnRealWindow(script: string, userAgent: string): void {
      invokedIpc.splice(0);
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
      const spy = vi.spyOn(window, "addEventListener").mockImplementation(
        (type: string, listener: EventListenerOrEventListenerObject, options?: boolean | AddEventListenerOptions) => {
          const capture = typeof options === "boolean" ? options : Boolean(options?.capture);
          installed.push([type, listener, capture]);
          origAdd(type, listener, options);
        },
      );
      try {
        new Function("window", "location", "CustomEvent", "navigator", script)(
          window,
          { pathname: "/" },
          CustomEvent,
          { userAgent },
        );
      } finally {
        spy.mockRestore();
      }
      expect(installed).toHaveLength(1);
      expect(installed[0][0]).toBe("keydown");
      expect(installed[0][2], "bridge must register in capture phase").toBe(true);
    }

    afterEach(() => {
      for (const [type, listener, capture] of installed.splice(0)) {
        window.removeEventListener(type, listener, capture);
      }
      invokedIpc.splice(0);
      document.body.innerHTML = "";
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

    test.each<[string, string, KeyInit]>([
      ["iPadOS Cmd+Shift+H", IPAD_DESKTOP_UA, { key: "H", code: "KeyH", metaKey: true, shiftKey: true }],
      ["Android Ctrl+Shift+H", ANDROID_UA, { key: "H", code: "KeyH", ctrlKey: true, shiftKey: true }],
    ])("%s stops immediate capture propagation before later window and document SPA listeners", (_label, ua, init) => {
      installOnRealWindow(extractMobileKeyBridgeScript(), ua);
      let laterWindowCaptureHits = 0;
      let laterDocBubbleHits = 0;
      const onWinCapture = () => {
        laterWindowCaptureHits += 1;
      };
      const onDocBubble = () => {
        laterDocBubbleHits += 1;
      };
      window.addEventListener("keydown", onWinCapture, true);
      document.addEventListener("keydown", onDocBubble);
      try {
        const event = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...init });
        document.body.dispatchEvent(event);
        expect(event.defaultPrevented).toBe(true);
        expect(laterWindowCaptureHits, "stopImmediatePropagation blocks later window capture listeners").toBe(0);
        expect(laterDocBubbleHits, "capture phase blocks document bubble listeners").toBe(0);
      } finally {
        window.removeEventListener("keydown", onWinCapture, true);
        document.removeEventListener("keydown", onDocBubble);
      }
    });

    test.each<[string, string, KeyInit, KeyInit]>([
      [
        "iPadOS",
        IPAD_DESKTOP_UA,
        { key: "/", code: "Slash", metaKey: true },
        { key: "H", code: "KeyH", metaKey: true, shiftKey: true },
      ],
      [
        "Android",
        ANDROID_UA,
        { key: "W", code: "KeyW", ctrlKey: true, shiftKey: true },
        { key: "H", code: "KeyH", ctrlKey: true, shiftKey: true },
      ],
    ])(
      "%s mobile mode yields to pane-tree even when e.target is an unrelated editor outside the panel, while absorbing Mod+Shift+H",
      (_label, ua, yieldedChord, hideChord) => {
        installOnRealWindow(extractMobileKeyBridgeScript(), ua);
        const panel = document.createElement("div");
        panel.setAttribute("data-chan-keyboard-owner", "pane-tree");
        const editor = document.createElement("div");
        editor.className = "cm-content";
        editor.tabIndex = 0;
        document.body.append(panel, editor);
        editor.focus();

        const commands: string[] = [];
        const onCmd = (e: Event) => {
          commands.push((e as CustomEvent<{ name: string }>).detail.name);
        };
        let laterCaptureHits = 0;
        const onLaterCapture = () => {
          laterCaptureHits += 1;
        };
        window.addEventListener("chan:command", onCmd);
        window.addEventListener("keydown", onLaterCapture, true);
        try {
          const yielded = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...yieldedChord });
          editor.dispatchEvent(yielded);
          expect(commands).toEqual([]);
          expect(invokedIpc).toEqual([]);
          expect(yielded.defaultPrevented).toBe(false);
          expect(laterCaptureHits, "yielded chord reaches later page capture listeners").toBe(1);

          laterCaptureHits = 0;
          const hidden = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...hideChord });
          editor.dispatchEvent(hidden);
          expect(commands).toEqual([]);
          expect(invokedIpc).toEqual([]);
          expect(hidden.defaultPrevented).toBe(true);
          expect(laterCaptureHits, "Mod+Shift+H is absorbed before later listeners").toBe(0);
        } finally {
          window.removeEventListener("chan:command", onCmd);
          window.removeEventListener("keydown", onLaterCapture, true);
        }
      },
    );

    test.each<[string, string, KeyInit, KeyInit]>([
      [
        "iPadOS",
        IPAD_DESKTOP_UA,
        { key: "r", code: "KeyR", metaKey: true },
        { key: "H", code: "KeyH", metaKey: true, shiftKey: true },
      ],
      [
        "Android",
        ANDROID_UA,
        { key: "R", code: "KeyR", ctrlKey: true, shiftKey: true },
        { key: "H", code: "KeyH", ctrlKey: true, shiftKey: true },
      ],
    ])(
      "%s mobile mode yields reload chords when hybrid-nav is mounted while still absorbing Mod+Shift+H",
      (_label, ua, reloadChord, hideChord) => {
        installOnRealWindow(extractMobileKeyBridgeScript(), ua);
        const appRoot = document.createElement("div");
        appRoot.setAttribute("data-chan-keyboard-owner", "hybrid-nav");
        document.body.append(appRoot);

        const commands: string[] = [];
        const onCmd = (e: Event) => {
          commands.push((e as CustomEvent<{ name: string }>).detail.name);
        };
        let laterCaptureHits = 0;
        const onLaterCapture = () => {
          laterCaptureHits += 1;
        };
        window.addEventListener("chan:command", onCmd);
        window.addEventListener("keydown", onLaterCapture, true);
        try {
          const reload = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...reloadChord });
          document.body.dispatchEvent(reload);
          expect(commands).toEqual([]);
          expect(invokedIpc).toEqual([]);
          expect(reload.defaultPrevented).toBe(false);
          expect(laterCaptureHits, "reload chord yields to Hybrid Nav").toBe(1);

          laterCaptureHits = 0;
          const hidden = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...hideChord });
          document.body.dispatchEvent(hidden);
          expect(commands).toEqual([]);
          expect(invokedIpc).toEqual([]);
          expect(hidden.defaultPrevented).toBe(true);
          expect(laterCaptureHits, "Mod+Shift+H stays absorbed during Hybrid Nav").toBe(0);
        } finally {
          window.removeEventListener("chan:command", onCmd);
          window.removeEventListener("keydown", onLaterCapture, true);
        }
      },
    );

    test.each(["pane-tree", "hybrid-nav"] as const)(
      "desktop mode does not yield to data-chan-keyboard-owner=%s (desktop behavior unchanged)",
      (owner) => {
        installOnRealWindow(KEY_BRIDGE, MAC_UA);
        const surface = document.createElement("div");
        surface.setAttribute("data-chan-keyboard-owner", owner);
        const input = document.createElement("input");
        surface.append(input);
        document.body.append(surface);
        const commands: string[] = [];
        const onCmd = (e: Event) => {
          commands.push((e as CustomEvent<{ name: string }>).detail.name);
        };
        window.addEventListener("chan:command", onCmd);
        try {
          const close = new KeyboardEvent("keydown", {
            bubbles: true,
            cancelable: true,
            key: "w",
            code: "KeyW",
            metaKey: true,
          });
          input.dispatchEvent(close);
          expect(commands).toEqual(["app.tab.close"]);
          expect(close.defaultPrevented).toBe(true);

          const reload = new KeyboardEvent("keydown", {
            bubbles: true,
            cancelable: true,
            key: "r",
            code: "KeyR",
            metaKey: true,
          });
          input.dispatchEvent(reload);
          expect(invokedIpc).toEqual(["reload_window"]);
          expect(reload.defaultPrevented).toBe(true);
        } finally {
          window.removeEventListener("chan:command", onCmd);
        }
      },
    );
  });
});

describe("mobile key bridge SPA chord matrix and layout regression pins", () => {
  afterEach(() => {
    document.body.innerHTML = "";
  });

  function focusSurface(surface: "terminal" | "editor" | "inactive terminal"): void {
    const root = document.createElement("div");
    root.className = surface === "editor" ? "editor" : "terminal-tab";
    if (surface === "terminal") root.classList.add("active");
    const input = document.createElement("textarea");
    root.append(input);
    document.body.append(root);
    input.focus();
  }

  describe.each<[string, string, KeyInit]>([
    ["iPadOS desktop UA Cmd+P", IPAD_DESKTOP_UA, { key: "p", code: "KeyP", metaKey: true }],
    ["iPadOS mobile UA Cmd+P", IPAD_MOBILE_UA, { key: "p", code: "KeyP", metaKey: true }],
    ["Android Ctrl+Shift+P", ANDROID_UA, { key: "P", code: "KeyP", ctrlKey: true, shiftKey: true }],
  ])("Computers shortcut on %s", (_label, ua, init) => {
    test("invokes the launcher once even with a focused terminal", () => {
      const expected = { commands: [], ipc: ["toggle_launcher_panel"], prevented: true };
      expect(pressMobileBridge(init, ua)).toEqual(expected);
      focusSurface("terminal");
      expect(pressMobileBridge(init, ua)).toEqual(expected);
      expect(pressMobileBridge({ key: "p", code: "KeyP", ctrlKey: true }, ua)).toEqual({
        commands: [], ipc: [], prevented: false,
      });
    });

    test.each(["pane-tree", "hybrid-nav"])("yields to %s", (owner) => {
      const panel = document.createElement("div");
      panel.setAttribute("data-chan-keyboard-owner", owner);
      document.body.append(panel);
      expect(pressMobileBridge(init, ua)).toEqual({ commands: [], ipc: [], prevented: false });
    });

    test("passes through without Tauri", () => {
      expect(pressMobileBridge(init, ua, { withoutTauri: true })).toEqual({
        commands: [], ipc: [], prevented: false,
      });
    });
  });

  describe.each([
    ["iPadOS desktop UA", IPAD_DESKTOP_UA],
    ["iPadOS mobile UA", IPAD_MOBILE_UA],
  ] as const)("iPadOS SPA chords (%s)", (_label, ua) => {
    test.each<[string, string, KeyInit]>([
      ["Cmd+/", "app.pane.splitRight", { key: "/", code: "Slash", metaKey: true }],
      ["Cmd+Shift+/", "app.pane.splitDown", { key: "?", code: "Slash", metaKey: true, shiftKey: true }],
      ["Cmd+[", "app.pane.prev", { key: "[", code: "BracketLeft", metaKey: true }],
      ["Cmd+]", "app.pane.next", { key: "]", code: "BracketRight", metaKey: true }],
      ["Cmd+Shift+[", "app.tab.prev", { key: "{", code: "BracketLeft", metaKey: true, shiftKey: true }],
      ["Cmd+Shift+]", "app.tab.next", { key: "}", code: "BracketRight", metaKey: true, shiftKey: true }],
      ["Cmd+1", "app.tab.jump:0", { key: "1", code: "Digit1", metaKey: true }],
      ["Cmd+9", "app.tab.jump:8", { key: "9", code: "Digit9", metaKey: true }],
      ["Cmd+T", "app.terminal.toggle", { key: "t", code: "KeyT", metaKey: true }],
      ["Cmd+Shift+T", "app.tab.reopenClosed", { key: "T", code: "KeyT", metaKey: true, shiftKey: true }],
      ["Cmd+W", "app.tab.close", { key: "w", code: "KeyW", metaKey: true }],
      ["Cmd+F (editor focus)", "app.find.open", { key: "f", code: "KeyF", metaKey: true }],
      ["Cmd+G", "app.find.next", { key: "g", code: "KeyG", metaKey: true }],
      ["Cmd+Shift+G", "app.find.prev", { key: "G", code: "KeyG", metaKey: true, shiftKey: true }],
      ["Cmd+R", "app.window.reload", { key: "r", code: "KeyR", metaKey: true }],
    ])("%s dispatches %s with zero IPC", (_name, expected, init) => {
      focusSurface("editor");
      expect(pressMobileBridge(init, ua)).toEqual({
        commands: [expected],
        ipc: [],
        prevented: true,
      });
    });

    test("Cmd+F releases to a focused terminal so terminal find opens, while Cmd+/ and Cmd+W still fire", () => {
      focusSurface("terminal");
      expect(pressMobileBridge({ key: "f", code: "KeyF", metaKey: true }, ua)).toEqual({
        commands: [],
        ipc: [],
        prevented: false,
      });
      expect(pressMobileBridge({ key: "f", code: "KeyF", ctrlKey: true }, ua)).toEqual({
        commands: [],
        ipc: [],
        prevented: false,
      });
      expect(pressMobileBridge({ key: "g", code: "KeyG", ctrlKey: true }, ua)).toEqual({
        commands: [],
        ipc: [],
        prevented: false,
      });
      expect(pressMobileBridge({ key: "/", code: "Slash", metaKey: true }, ua)).toEqual({
        commands: ["app.pane.splitRight"],
        ipc: [],
        prevented: true,
      });
      expect(pressMobileBridge({ key: "w", code: "KeyW", metaKey: true }, ua)).toEqual({
        commands: ["app.tab.close"],
        ipc: [],
        prevented: true,
      });
    });

    test("Cmd+F opens editor find on an inactive terminal or empty document", () => {
      focusSurface("inactive terminal");
      expect(pressMobileBridge({ key: "f", code: "KeyF", metaKey: true }, ua)).toEqual({
        commands: ["app.find.open"],
        ipc: [],
        prevented: true,
      });
      document.body.innerHTML = "";
      expect(pressMobileBridge({ key: "f", code: "KeyF", metaKey: true }, ua)).toEqual({
        commands: ["app.find.open"],
        ipc: [],
        prevented: true,
      });
    });

    test("non-US layouts (Dvorak, QWERTZ) and IME/Dead guards stay aligned with desktop", () => {
      expect(pressMobileBridge({ key: "/", code: "BracketLeft", metaKey: true }, ua)).toEqual({
        commands: ["app.pane.splitRight"],
        ipc: [],
        prevented: true,
      });
      expect(pressMobileBridge({ key: "?", code: "Minus", metaKey: true, shiftKey: true }, ua)).toEqual({
        commands: ["app.pane.splitDown"],
        ipc: [],
        prevented: true,
      });
      expect(pressMobileBridge({ key: "/", code: "Slash", metaKey: true, isComposing: true }, ua)).toEqual({
        commands: [],
        ipc: [],
        prevented: false,
      });
      expect(pressMobileBridge({ key: "Process", code: "Slash", metaKey: true }, ua)).toEqual({
        commands: [],
        ipc: [],
        prevented: false,
      });
      expect(pressMobileBridge({ key: "Dead", code: "BracketLeft", metaKey: true }, ua)).toEqual({
        commands: [],
        ipc: [],
        prevented: false,
      });
    });

    test.each<[string, KeyInit]>([
      ["Cmd+K", { key: "k", code: "KeyK", metaKey: true }],
      ["Cmd+.", { key: ".", code: "Period", metaKey: true }],
      ["Cmd+,", { key: ",", code: "Comma", metaKey: true }],
      ["Cmd+Shift+A", { key: "A", code: "KeyA", metaKey: true, shiftKey: true }],
      ["Cmd+Shift+P", { key: "P", code: "KeyP", metaKey: true, shiftKey: true }],
      ["Cmd+Shift+S", { key: "S", code: "KeyS", metaKey: true, shiftKey: true }],
    ])("page-owned %s stays unclaimed by the mobile bridge", (_name, init) => {
      expect(pressMobileBridge(init, ua)).toEqual({ commands: [], ipc: [], prevented: false });
    });
  });

  describe("Android off-mac SPA subset regression pins", () => {
    test.each<[string, string, KeyInit]>([
      ["Ctrl+Shift+T", "app.terminal.toggle", { key: "T", code: "KeyT", ctrlKey: true, shiftKey: true }],
      ["Ctrl+Alt+Shift+T", "app.tab.reopenClosed", { key: "T", code: "KeyT", ctrlKey: true, altKey: true, shiftKey: true }],
      ["Ctrl+Shift+W", "app.tab.close", { key: "W", code: "KeyW", ctrlKey: true, shiftKey: true }],
      ["Ctrl+1", "app.tab.jump:0", { key: "1", code: "Digit1", ctrlKey: true }],
      ["Ctrl+9", "app.tab.jump:8", { key: "9", code: "Digit9", ctrlKey: true }],
      ["Ctrl+Shift+[", "app.tab.prev", { key: "{", code: "BracketLeft", ctrlKey: true, shiftKey: true }],
      ["Ctrl+Shift+]", "app.tab.next", { key: "}", code: "BracketRight", ctrlKey: true, shiftKey: true }],
      ["Ctrl+F (editor focus)", "app.find.open", { key: "f", code: "KeyF", ctrlKey: true }],
      ["Ctrl+G (editor focus)", "app.find.next", { key: "g", code: "KeyG", ctrlKey: true }],
      ["Ctrl+Shift+G", "app.find.prev", { key: "G", code: "KeyG", ctrlKey: true, shiftKey: true }],
      ["Ctrl+Shift+R", "app.window.reload", { key: "R", code: "KeyR", ctrlKey: true, shiftKey: true }],
    ])("%s dispatches %s with zero IPC", (_name, expected, init) => {
      focusSurface("editor");
      expect(pressMobileBridge(init, ANDROID_UA)).toEqual({
        commands: [expected],
        ipc: [],
        prevented: true,
      });
    });

    test("Ctrl+F and Ctrl+G release to a focused terminal on Android", () => {
      focusSurface("terminal");
      expect(pressMobileBridge({ key: "f", code: "KeyF", ctrlKey: true }, ANDROID_UA)).toEqual({
        commands: [],
        ipc: [],
        prevented: false,
      });
      expect(pressMobileBridge({ key: "g", code: "KeyG", ctrlKey: true }, ANDROID_UA)).toEqual({
        commands: [],
        ipc: [],
        prevented: false,
      });
    });

    test.each<[string, KeyInit]>([
      ["Ctrl+W", { key: "w", code: "KeyW", ctrlKey: true }],
      ["Ctrl+R", { key: "r", code: "KeyR", ctrlKey: true }],
      ["Ctrl+T", { key: "t", code: "KeyT", ctrlKey: true }],
      ["Ctrl+[", { key: "[", code: "BracketLeft", ctrlKey: true }],
      ["Ctrl+]", { key: "]", code: "BracketRight", ctrlKey: true }],
      ["Ctrl+/", { key: "/", code: "Slash", ctrlKey: true }],
      ["AltGr+W typing character", { key: "\u00e5", code: "KeyW", ctrlKey: true, altKey: true, altGraph: true }],
    ])("unclaimed Android chord %s passes through", (_name, init) => {
      expect(pressMobileBridge(init, ANDROID_UA)).toEqual({ commands: [], ipc: [], prevented: false });
    });

    test("AltGr with plain ASCII letter keeps Ctrl+Alt+Shift+T working on Android", () => {
      expect(
        pressMobileBridge(
          { key: "T", code: "KeyT", ctrlKey: true, altKey: true, shiftKey: true, altGraph: true },
          ANDROID_UA,
        ),
      ).toEqual({
        commands: ["app.tab.reopenClosed"],
        ipc: [],
        prevented: true,
      });
    });
  });

  describe("mobile mode matches KEY_VECTORS layout parity with zero IPC", () => {
    const cases = KEY_VECTORS.flatMap((v) => {
      const us = usEquivalent(v);
      if (!us) return [];
      const platforms = v.mac ? [IPAD_DESKTOP_UA] : [ANDROID_UA, IPAD_DESKTOP_UA];
      return platforms.map((ua) => [`${v.name} (${ua === IPAD_DESKTOP_UA ? "iPadOS" : "Android"})`, v, us, ua] as const);
    });

    test("mobile differential covers claimed chords with zero IPC", () => {
      const claimed = cases.filter(([, , us, ua]) => {
        const mod = ua === IPAD_DESKTOP_UA ? CMD : { ctrlKey: true };
        const outcome = pressMobileBridge({ ...us, ...mod }, ua);
        expect(outcome.ipc).toEqual([]);
        return outcome.commands.length > 0;
      });
      expect(claimed.length).toBeGreaterThanOrEqual(8);
    });

    test.each(cases)("%s", (_name, v, us, ua) => {
      const mod = ua === IPAD_DESKTOP_UA ? CMD : { ctrlKey: true };
      const typed = pressMobileBridge({ ...v.event, ...mod }, ua);
      const reference = pressMobileBridge({ ...us, ...mod }, ua);
      expect(typed.ipc).toEqual([]);
      expect(typed).toEqual(reference);
    });
  });
});
