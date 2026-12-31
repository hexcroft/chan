import { describe, expect, test } from "vitest";
import {
  isModifierKeyCode,
  VNC_BAR_KEYS,
  VNC_FUNCTION_KEYS,
  VNC_MODIFIERS,
  vncCodeForAsciiChar,
  vncKeysymForChar,
  XK_BackSpace,
  XK_Return,
  XK_Tab,
} from "./keys";

describe("VNC keysym helpers", () => {
  test("maps ASCII, Latin-1, control, and Unicode characters to X11 keysyms", () => {
    expect(vncKeysymForChar("a")).toBe(0x61);
    expect(vncKeysymForChar("Z")).toBe(0x5a);
    expect(vncKeysymForChar(" ")).toBe(0x20);
    expect(vncKeysymForChar("\n")).toBe(XK_Return);
    expect(vncKeysymForChar("\t")).toBe(XK_Tab);
    expect(vncKeysymForChar("\b")).toBe(XK_BackSpace);
    expect(vncKeysymForChar("é")).toBe(0xe9);
    expect(vncKeysymForChar("€")).toBe(0x01000000 | 0x20ac);
    expect(vncKeysymForChar("")).toBeNull();
  });

  test("maps ASCII printable characters to DOM KeyboardEvent codes", () => {
    expect(vncCodeForAsciiChar("a")).toBe("KeyA");
    expect(vncCodeForAsciiChar("Q")).toBe("KeyQ");
    expect(vncCodeForAsciiChar("7")).toBe("Digit7");
    expect(vncCodeForAsciiChar(" ")).toBe("Space");
    expect(vncCodeForAsciiChar("/")).toBe("Slash");
    expect(vncCodeForAsciiChar("?")).toBe("Slash");
    expect(vncCodeForAsciiChar("é")).toBeNull();
  });

  test("identifies modifier key codes and covers F1-F12 plus core modifiers", () => {
    expect(isModifierKeyCode("ControlLeft")).toBe(true);
    expect(isModifierKeyCode("MetaRight")).toBe(true);
    expect(isModifierKeyCode("KeyA")).toBe(false);
    expect(VNC_MODIFIERS.map((m) => m.id)).toEqual(["ctrl", "alt", "super", "shift"]);
    expect(VNC_FUNCTION_KEYS).toHaveLength(12);
    for (const fn of VNC_FUNCTION_KEYS) {
      expect(VNC_BAR_KEYS[fn.id]).toBeDefined();
    }
  });
});
