// X11 keysyms and key-bar descriptors for VNC sessions.
//
// Standard RFB key events send X11 keysyms plus optional DOM `KeyboardEvent.code`
// (which noVNC translates to XT scancodes when QEMU Extended Key Event is
// negotiated). Centralizing the keysym table here keeps VncKeyBar and mobile
// soft-keyboard text injection consistent and testable without a DOM canvas.

export const XK_BackSpace = 0xff08;
export const XK_Tab = 0xff09;
export const XK_Return = 0xff0d;
export const XK_Escape = 0xff1b;
export const XK_Delete = 0xffff;

export const XK_Left = 0xff51;
export const XK_Up = 0xff52;
export const XK_Right = 0xff53;
export const XK_Down = 0xff54;

export const XK_F1 = 0xffbe;
export const XK_F2 = 0xffbf;
export const XK_F3 = 0xffc0;
export const XK_F4 = 0xffc1;
export const XK_F5 = 0xffc2;
export const XK_F6 = 0xffc3;
export const XK_F7 = 0xffc4;
export const XK_F8 = 0xffc5;
export const XK_F9 = 0xffc6;
export const XK_F10 = 0xffc7;
export const XK_F11 = 0xffc8;
export const XK_F12 = 0xffc9;

export const XK_Shift_L = 0xffe1;
export const XK_Control_L = 0xffe3;
export const XK_Alt_L = 0xffe9;
export const XK_Super_L = 0xffeb;

export type VncModifierId = "ctrl" | "alt" | "super" | "shift";

export type VncModifierSpec = {
  readonly id: VncModifierId;
  readonly label: string;
  readonly ariaLabel: string;
  readonly keysym: number;
  readonly code: string;
};

export const VNC_MODIFIERS: readonly VncModifierSpec[] = [
  { id: "ctrl", label: "Ctrl", ariaLabel: "Control modifier", keysym: XK_Control_L, code: "ControlLeft" },
  { id: "alt", label: "Alt", ariaLabel: "Alt modifier", keysym: XK_Alt_L, code: "AltLeft" },
  { id: "super", label: "Super", ariaLabel: "Super or Command modifier", keysym: XK_Super_L, code: "MetaLeft" },
  { id: "shift", label: "Shift", ariaLabel: "Shift modifier", keysym: XK_Shift_L, code: "ShiftLeft" },
];

export const VNC_MODIFIER_BY_ID: Readonly<Record<VncModifierId, VncModifierSpec>> = {
  ctrl: VNC_MODIFIERS[0]!,
  alt: VNC_MODIFIERS[1]!,
  super: VNC_MODIFIERS[2]!,
  shift: VNC_MODIFIERS[3]!,
};

export type VncBarKeyId =
  | "esc"
  | "tab"
  | "left"
  | "down"
  | "up"
  | "right"
  | "f1"
  | "f2"
  | "f3"
  | "f4"
  | "f5"
  | "f6"
  | "f7"
  | "f8"
  | "f9"
  | "f10"
  | "f11"
  | "f12";

export type VncKeySpec = {
  readonly keysym: number;
  readonly code: string;
};

export const VNC_BAR_KEYS: Readonly<Record<VncBarKeyId, VncKeySpec>> = {
  esc: { keysym: XK_Escape, code: "Escape" },
  tab: { keysym: XK_Tab, code: "Tab" },
  left: { keysym: XK_Left, code: "ArrowLeft" },
  down: { keysym: XK_Down, code: "ArrowDown" },
  up: { keysym: XK_Up, code: "ArrowUp" },
  right: { keysym: XK_Right, code: "ArrowRight" },
  f1: { keysym: XK_F1, code: "F1" },
  f2: { keysym: XK_F2, code: "F2" },
  f3: { keysym: XK_F3, code: "F3" },
  f4: { keysym: XK_F4, code: "F4" },
  f5: { keysym: XK_F5, code: "F5" },
  f6: { keysym: XK_F6, code: "F6" },
  f7: { keysym: XK_F7, code: "F7" },
  f8: { keysym: XK_F8, code: "F8" },
  f9: { keysym: XK_F9, code: "F9" },
  f10: { keysym: XK_F10, code: "F10" },
  f11: { keysym: XK_F11, code: "F11" },
  f12: { keysym: XK_F12, code: "F12" },
};

export const VNC_FUNCTION_KEYS: readonly { readonly id: VncBarKeyId; readonly label: string }[] = [
  { id: "f1", label: "F1" },
  { id: "f2", label: "F2" },
  { id: "f3", label: "F3" },
  { id: "f4", label: "F4" },
  { id: "f5", label: "F5" },
  { id: "f6", label: "F6" },
  { id: "f7", label: "F7" },
  { id: "f8", label: "F8" },
  { id: "f9", label: "F9" },
  { id: "f10", label: "F10" },
  { id: "f11", label: "F11" },
  { id: "f12", label: "F12" },
];

/// Map a single Unicode character to its RFB X11 keysym (Latin-1 maps
/// directly to its codepoint; other BMP/Unicode codepoints use the standard
/// `0x01000000 | codepoint` offset).
export function vncKeysymForChar(ch: string): number | null {
  const cp = ch.codePointAt(0);
  if (cp === undefined) return null;
  if (cp === 0x0a || cp === 0x0d) return XK_Return;
  if (cp === 0x09) return XK_Tab;
  if (cp === 0x08) return XK_BackSpace;
  if (cp >= 0x20 && cp <= 0x7e) return cp;
  if (cp >= 0xa0 && cp <= 0xff) return cp;
  if (cp > 0xff && cp <= 0x10ffff) return 0x01000000 | cp;
  return null;
}

/// Best-effort DOM `KeyboardEvent.code` for a printable ASCII character so
/// QEMU Extended Key Event receives an XT scancode alongside the keysym when
/// typing from a mobile soft keyboard.
export function vncCodeForAsciiChar(ch: string): string | null {
  if (ch.length !== 1) return null;
  const code = ch.charCodeAt(0);
  if (code >= 0x61 && code <= 0x7a) return `Key${ch.toUpperCase()}`;
  if (code >= 0x41 && code <= 0x5a) return `Key${ch}`;
  if (code >= 0x30 && code <= 0x39) return `Digit${ch}`;
  switch (ch) {
    case " ":
      return "Space";
    case "\n":
    case "\r":
      return "Enter";
    case "\t":
      return "Tab";
    case "-":
    case "_":
      return "Minus";
    case "=":
    case "+":
      return "Equal";
    case "[":
    case "{":
      return "BracketLeft";
    case "]":
    case "}":
      return "BracketRight";
    case "\\":
    case "|":
      return "Backslash";
    case ";":
    case ":":
      return "Semicolon";
    case "'":
    case '"':
      return "Quote";
    case "`":
    case "~":
      return "Backquote";
    case ",":
    case "<":
      return "Comma";
    case ".":
    case ">":
      return "Period";
    case "/":
    case "?":
      return "Slash";
    default:
      return null;
  }
}

/// Whether a DOM `KeyboardEvent.code` is a modifier key itself (pressing a
/// modifier alone must not consume a latched one-shot modifier on the bar).
export function isModifierKeyCode(code: string): boolean {
  return (
    code === "ControlLeft" ||
    code === "ControlRight" ||
    code === "AltLeft" ||
    code === "AltRight" ||
    code === "ShiftLeft" ||
    code === "ShiftRight" ||
    code === "MetaLeft" ||
    code === "MetaRight"
  );
}
