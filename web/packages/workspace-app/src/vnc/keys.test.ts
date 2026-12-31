import { describe, expect, test } from "vitest";
import {
  isModifierKeyCode,
  VNC_BAR_KEYS,
  VNC_FUNCTION_KEYS,
  VNC_MODIFIERS,
  vncKeysymForChar,
  vncUsKey,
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
    expect(vncKeysymForChar("\u00e9")).toBe(0xe9);
    expect(vncKeysymForChar("\u20ac")).toBe(0x01000000 | 0x20ac);
    expect(vncKeysymForChar("")).toBeNull();
  });

  test("maps every printable ASCII character to a US key with the correct Shift state", () => {
    const plain = "abcdefghijklmnopqrstuvwxyz0123456789`-=[]\\;',./";
    const shifted = "ABCDEFGHIJKLMNOPQRSTUVWXYZ)!@#$%^&*(~_+{}|:\"<>?";
    const codes = [
      ...[..."ABCDEFGHIJKLMNOPQRSTUVWXYZ"].map((ch) => "Key" + ch),
      ...[..."0123456789"].map((ch) => "Digit" + ch),
      "Backquote", "Minus", "Equal", "BracketLeft", "BracketRight", "Backslash",
      "Semicolon", "Quote", "Comma", "Period", "Slash",
    ];
    expect(codes).toHaveLength(47);
    codes.forEach((code, index) => {
      expect(vncUsKey(plain[index]!)).toEqual({ code, shift: false });
      expect(vncUsKey(shifted[index]!)).toEqual({ code, shift: true });
    });
    expect(vncUsKey(" ")).toEqual({ code: "Space", shift: false });
    for (const ch of ["", "\n", "\u007f", "\u00e9", "\u20ac", "\u{1f680}"]) {
      expect(vncUsKey(ch)).toBeNull();
    }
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
