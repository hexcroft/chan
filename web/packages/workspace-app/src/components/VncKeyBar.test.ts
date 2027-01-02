// @vitest-environment jsdom

import { flushSync, mount, unmount } from "svelte";
import { afterEach, describe, expect, test, vi } from "vitest";
import VncKeyBar from "./VncKeyBar.svelte";
import type { LatchMode } from "../terminal/mobileKeyboard";
import type { VncBarKeyId, VncModifierId } from "../vnc/keys";

const mounted: Array<Record<string, unknown>> = [];

afterEach(() => {
  for (const component of mounted.splice(0)) unmount(component);
  document.body.innerHTML = "";
  vi.useRealTimers();
});

function defaultModifiers(
  overrides: Partial<Record<VncModifierId, LatchMode>> = {},
): Record<VncModifierId, LatchMode> {
  return {
    ctrl: "off",
    alt: "off",
    super: "off",
    shift: "off",
    ...overrides,
  };
}

describe("VncKeyBar", () => {
  test("dispatches Esc, Tab, modifiers, CAD, Paste, and F1-F12 without stealing focus", () => {
    const onToggleModifier = vi.fn();
    const onKey = vi.fn();
    const onCtrlAltDel = vi.fn();
    const onPaste = vi.fn();
    const target = document.createElement("div");
    document.body.append(target);

    mounted.push(
      mount(VncKeyBar, {
        target,
        props: {
          modifiers: defaultModifiers({ ctrl: "oneshot", alt: "locked" }),
          onToggleModifier,
          onKey,
          onCtrlAltDel,
          onPaste,
        },
      }),
    );
    flushSync();

    const escBtn = target.querySelector<HTMLButtonElement>('[data-vnc-key="esc"]')!;
    const md = new MouseEvent("mousedown", { bubbles: true, cancelable: true });
    escBtn.dispatchEvent(md);
    expect(md.defaultPrevented).toBe(true);
    escBtn.click();
    expect(onKey).toHaveBeenCalledWith("esc");

    const ctrlBtn = target.querySelector<HTMLButtonElement>('[data-vnc-modifier="ctrl"]')!;
    expect(ctrlBtn.dataset.latchMode).toBe("oneshot");
    expect(ctrlBtn.getAttribute("aria-pressed")).toBe("true");
    expect(ctrlBtn.classList.contains("active")).toBe(true);
    expect(ctrlBtn.classList.contains("locked")).toBe(false);
    ctrlBtn.click();
    expect(onToggleModifier).toHaveBeenCalledWith("ctrl");

    const altBtn = target.querySelector<HTMLButtonElement>('[data-vnc-modifier="alt"]')!;
    expect(altBtn.dataset.latchMode).toBe("locked");
    expect(altBtn.classList.contains("locked")).toBe(true);

    target.querySelector<HTMLButtonElement>('[data-vnc-action="ctrl-alt-del"]')!.click();
    expect(onCtrlAltDel).toHaveBeenCalledTimes(1);

    target.querySelector<HTMLButtonElement>('[data-vnc-action="paste"]')!.click();
    expect(onPaste).toHaveBeenCalledTimes(1);

    // Function row is hidden until Fn is toggled.
    expect(target.querySelector('[data-vnc-key="f4"]')).toBeNull();
    target.querySelector<HTMLButtonElement>('[data-vnc-action="fn"]')!.click();
    flushSync();
    const f4 = target.querySelector<HTMLButtonElement>('[data-vnc-key="f4"]')!;
    expect(f4).not.toBeNull();
    f4.click();
    expect(onKey).toHaveBeenCalledWith("f4");
  });

  test("repeats arrows while held and stops on pointerup", () => {
    vi.useFakeTimers();
    const keys: VncBarKeyId[] = [];
    const target = document.createElement("div");
    document.body.append(target);

    mounted.push(
      mount(VncKeyBar, {
        target,
        props: {
          modifiers: defaultModifiers(),
          onToggleModifier: () => {},
          onKey: (key) => keys.push(key),
          onCtrlAltDel: () => {},
          onPaste: () => {},
        },
      }),
    );
    flushSync();

    const rightBtn = target.querySelector<HTMLButtonElement>('[data-vnc-key="right"]')!;
    rightBtn.dispatchEvent(new Event("pointerdown", { bubbles: true, cancelable: true }));
    expect(keys).toEqual(["right"]);

    vi.advanceTimersByTime(350 + 65 * 2);
    expect(keys.length).toBeGreaterThanOrEqual(4);

    const beforeRelease = keys.length;
    rightBtn.dispatchEvent(new Event("pointerup", { bubbles: true }));
    // Synthetic click after pointerup is suppressed because pointerdown already sent.
    rightBtn.click();
    vi.advanceTimersByTime(500);
    expect(keys.length).toBe(beforeRelease);
  });

  test("disables controls in view-only mode and exposes soft-keyboard toggle on touch hosts", () => {
    const onToggleSoftKeyboard = vi.fn();
    const target = document.createElement("div");
    document.body.append(target);

    mounted.push(
      mount(VncKeyBar, {
        target,
        props: {
          modifiers: defaultModifiers(),
          touchHost: true,
          softKeyboardOpen: false,
          viewOnly: false,
          onToggleModifier: () => {},
          onKey: () => {},
          onCtrlAltDel: () => {},
          onPaste: () => {},
          onToggleSoftKeyboard,
        },
      }),
    );
    flushSync();

    const kbBtn = target.querySelector<HTMLButtonElement>('[data-vnc-action="soft-keyboard"]')!;
    expect(kbBtn).not.toBeNull();
    expect(kbBtn.disabled).toBe(false);
    kbBtn.click();
    expect(onToggleSoftKeyboard).toHaveBeenCalledTimes(1);

    const viewOnlyTarget = document.createElement("div");
    document.body.append(viewOnlyTarget);
    mounted.push(
      mount(VncKeyBar, {
        target: viewOnlyTarget,
        props: {
          modifiers: defaultModifiers(),
          fnOpen: true,
          viewOnly: true,
          onToggleModifier: () => {},
          onKey: () => {},
          onCtrlAltDel: () => {},
          onPaste: () => {},
        },
      }),
    );
    flushSync();
    expect(viewOnlyTarget.querySelector<HTMLButtonElement>('[data-vnc-key="esc"]')!.disabled).toBe(
      true,
    );
    expect(viewOnlyTarget.querySelector('[data-vnc-key="f1"]')).toBeNull();
  });
});
