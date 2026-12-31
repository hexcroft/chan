// @vitest-environment jsdom

import { flushSync, mount, tick, unmount } from "svelte";
import { afterEach, describe, expect, test, vi } from "vitest";
import { privacy } from "@chan/web-shared/privacy";
import { setSocketFactory } from "../api/transport";
import * as desktop from "../api/desktop";
import { markClientDetached } from "../api/clientSession";
import { promptState, setCoverBlocking } from "../state/store.svelte";
import { setVncRfbLoaderForTests, type VncRfbInstance, type VncRfbOptions } from "../vnc/loader";
import { XK_Alt_L, XK_Control_L, XK_Escape, XK_Shift_L } from "../vnc/keys";
import { commandById } from "../state/commands";
import { activePane, activeTabInPane, serializeLayout, type VncTab as VncTabState } from "../state/tabs.svelte";
import { resetLayout } from "../__tests__/tabs";
import VncTab from "./VncTab.svelte";

class FakeSocket extends EventTarget {
  readonly url: string;
  readyState: number = WebSocket.CONNECTING;
  binaryType: BinaryType = "arraybuffer";
  protocol = "binary";
  onopen: ((ev: Event) => void) | null = null;
  onmessage: ((ev: MessageEvent) => void) | null = null;
  onclose: ((ev: CloseEvent) => void) | null = null;
  onerror: ((ev: Event) => void) | null = null;
  closed = false;

  constructor(url: string) {
    super();
    this.url = url;
  }

  send(): void {}

  close(code = 1000, reason = ""): void {
    if (this.closed) return;
    this.closed = true;
    this.readyState = WebSocket.CLOSED;
    this.emitClose(code, reason);
  }

  emitClose(code: number, reason: string): void {
    this.readyState = WebSocket.CLOSED;
    const ev = new CloseEvent("close", { code, reason, wasClean: code !== 1006 });
    this.dispatchEvent(ev);
    this.onclose?.(ev);
  }
}

class FakeRfb extends EventTarget implements VncRfbInstance {
  static instances: FakeRfb[] = [];

  readonly container: HTMLElement;
  readonly channel: string | WebSocket;
  readonly options?: VncRfbOptions;
  readonly canvas: HTMLCanvasElement;
  readonly canvasKeydowns: string[] = [];

  background = "";
  scaleViewport = false;
  clipViewport = false;
  dragViewport = false;
  resizeSession = false;
  viewOnly = false;
  focusOnClick = false;

  sentKeys: Array<{ keysym: number; code?: string | null; down?: boolean }> = [];
  sentCredentials: Array<{ username?: string; password?: string; target?: string }> = [];
  ctrlAltDelCount = 0;
  pastedTexts: string[] = [];
  disconnected = false;
  focused = false;

  constructor(container: HTMLElement, channel: string | WebSocket, options?: VncRfbOptions) {
    super();
    this.container = container;
    this.channel = channel;
    this.options = options;
    const wrap = document.createElement("div");
    this.canvas = document.createElement("canvas");
    this.canvas.tabIndex = 0;
    this.canvas.addEventListener("keydown", (e) => {
      this.canvasKeydowns.push(e.key);
      e.stopPropagation();
      e.preventDefault();
    });
    wrap.append(this.canvas);
    container.append(wrap);
    FakeRfb.instances.push(this);
  }

  focus(): void {
    this.focused = true;
    this.canvas.focus();
  }

  blur(): void {
    this.focused = false;
    this.canvas.blur();
  }

  disconnect(): void {
    this.disconnected = true;
  }

  sendCredentials(credentials: { username?: string; password?: string; target?: string }): void {
    this.sentCredentials.push({ ...credentials });
  }

  sendCtrlAltDel(): void {
    this.ctrlAltDelCount += 1;
  }

  sendKey(keysym: number, code?: string | null, down?: boolean): void {
    if (!this.viewOnly) this.sentKeys.push({ keysym, code, down });
  }

  clipboardPasteFrom(text: string): void {
    this.pastedTexts.push(text);
  }

  emitConnect(): void {
    this.dispatchEvent(new CustomEvent("connect"));
  }

  emitCredentialsRequired(types: string[]): void {
    this.dispatchEvent(new CustomEvent("credentialsrequired", { detail: { types } }));
  }

  emitDisconnect(clean: boolean): void {
    this.dispatchEvent(new CustomEvent("disconnect", { detail: { clean } }));
  }
}

const mounted: Array<Record<string, unknown>> = [];
let sockets: FakeSocket[] = [];

afterEach(async () => {
  for (const component of mounted.splice(0)) await unmount(component);
  document.body.innerHTML = "";
  FakeRfb.instances = [];
  sockets = [];
  privacy.enabled = false;
  promptState.open = false;
  setCoverBlocking("screensaver", false);
  setSocketFactory(null);
  setVncRfbLoaderForTests(null);
  vi.restoreAllMocks();
});

function makeVncTab(partial: Partial<VncTabState> = {}): VncTabState {
  return {
    kind: "vnc",
    id: "vnc-test-1",
    title: "127.0.0.1:5901",
    target: { kind: "tcp", host: "127.0.0.1", port: 5901 },
    scaleMode: "fit",
    viewOnly: false,
    keyBarOpen: true,
    ...partial,
  };
}

async function mountVnc(tab: VncTabState, opts: { active?: boolean; focused?: boolean } = {}) {
  setSocketFactory((url) => {
    const sock = new FakeSocket(url);
    sockets.push(sock);
    return sock as unknown as WebSocket;
  });
  setVncRfbLoaderForTests(async () => FakeRfb);
  resetLayout([tab], { id: "pane-1" });

  const target = document.createElement("div");
  document.body.append(target);
  const component = mount(VncTab, {
    target,
    props: {
      tab: activeTabInPane(activePane()) as VncTabState,
      paneId: "pane-1",
      side: "a",
      active: opts.active ?? true,
      focused: opts.focused ?? true,
    },
  });
  mounted.push(component);
  await tick();
  await Promise.resolve();
  flushSync();
  return target;
}

describe("VncTab", () => {
  test("opens a bare absolute socket path from New VNC", () => {
    resetLayout([], { id: "pane-1" });
    commandById("app.vnc.open")!.run("/tmp/qemu.sock");
    expect(activeTabInPane(activePane())).toMatchObject({
      kind: "vnc",
      target: { kind: "unix", path: "/tmp/qemu.sock" },
    });
  });

  test("connects over /api/vnc/ws, shows key bar by default, and handles sticky modifiers + blur release", async () => {
    const tab = makeVncTab();
    const el = await mountVnc(tab);

    expect(sockets).toHaveLength(1);
    expect(sockets[0]!.url).toContain("/api/vnc/ws?host=127.0.0.1&port=5901");
    expect(FakeRfb.instances).toHaveLength(1);
    const rfb = FakeRfb.instances[0]!;
    expect(rfb.scaleViewport).toBe(true);
    expect(rfb.viewOnly).toBe(false);

    // Connecting overlay visible until RFB emits connect.
    expect(el.textContent).toContain("Connecting to 127.0.0.1:5901");

    rfb.emitConnect();
    flushSync();
    expect(el.querySelector(".vnc-overlay")).toBeNull();

    // Arm Ctrl (one-shot) -> sends Ctrl down; click Esc -> sends Esc down+up and releases Ctrl.
    const ctrlBtn = el.querySelector<HTMLButtonElement>('[data-vnc-modifier="ctrl"]')!;
    ctrlBtn.click();
    flushSync();
    expect(rfb.sentKeys).toEqual([{ keysym: XK_Control_L, code: "ControlLeft", down: true }]);

    el.querySelector<HTMLButtonElement>('[data-vnc-key="esc"]')!.click();
    flushSync();
    expect(rfb.sentKeys).toEqual([
      { keysym: XK_Control_L, code: "ControlLeft", down: true },
      { keysym: XK_Escape, code: "Escape", down: true },
      { keysym: XK_Escape, code: "Escape", down: false },
      { keysym: XK_Control_L, code: "ControlLeft", down: false },
    ]);
    expect(ctrlBtn.dataset.latchMode).toBe("off");

    // Lock Alt (two clicks: oneshot -> locked) and verify window blur releases it safely.
    rfb.sentKeys = [];
    const altBtn = el.querySelector<HTMLButtonElement>('[data-vnc-modifier="alt"]')!;
    altBtn.click();
    altBtn.click();
    flushSync();
    expect(altBtn.dataset.latchMode).toBe("locked");
    expect(rfb.sentKeys).toEqual([{ keysym: XK_Alt_L, code: "AltLeft", down: true }]);

    window.dispatchEvent(new Event("blur"));
    flushSync();
    expect(altBtn.dataset.latchMode).toBe("off");
    expect(rfb.sentKeys).toEqual([
      { keysym: XK_Alt_L, code: "AltLeft", down: true },
      { keysym: XK_Alt_L, code: "AltLeft", down: false },
    ]);
  });

  test("prompts for credentials inline without ever persisting them to layout", async () => {
    const tab = makeVncTab();
    const el = await mountVnc(tab);
    const rfb = FakeRfb.instances[0]!;

    rfb.emitCredentialsRequired(["username", "password"]);
    flushSync();

    const inputs = [...el.querySelectorAll<HTMLInputElement>(".vnc-auth-form input")];
    expect(inputs).toHaveLength(2);
    inputs[0]!.value = "alice";
    inputs[0]!.dispatchEvent(new Event("input", { bubbles: true }));
    inputs[1]!.value = "s3cr3t-pass";
    inputs[1]!.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();

    el.querySelector<HTMLFormElement>(".vnc-auth-form")!.dispatchEvent(
      new Event("submit", { bubbles: true, cancelable: true }),
    );
    flushSync();

    expect(rfb.sentCredentials).toEqual([{ username: "alice", password: "s3cr3t-pass" }]);
    const saved = JSON.stringify(serializeLayout({ terminalSessions: true }));
    expect(saved).not.toContain("s3cr3t-pass");
    expect(saved).not.toContain("alice");
  });

  test("surfaces server dial-failure close reason and reconnects on click", async () => {
    const tab = makeVncTab();
    const el = await mountVnc(tab);
    const sock = sockets[0]!;
    const rfb = FakeRfb.instances[0]!;

    sock.emitClose(4002, "failed to connect to 127.0.0.1:5901: connection refused");
    rfb.emitDisconnect(false);
    flushSync();

    expect(el.textContent).toContain("failed to connect to 127.0.0.1:5901: connection refused");

    const reconnectBtn = [...el.querySelectorAll<HTMLButtonElement>(".vnc-btn")].find(
      (btn) => btn.textContent?.trim() === "Reconnect",
    )!;
    reconnectBtn.click();
    await tick();
    await Promise.resolve();
    flushSync();

    expect(sockets).toHaveLength(2);
    expect(FakeRfb.instances).toHaveLength(2);
  });

  test("escapes chan shortcuts before noVNC canvas while letting normal keys reach guest", async () => {
    const tab = makeVncTab();
    await mountVnc(tab);
    const rfb = FakeRfb.instances[0]!;
    rfb.emitConnect();
    flushSync();

    const docKeys: string[] = [];
    const onDocKey = (e: KeyboardEvent) => {
      if (e.key === "k" && (e.ctrlKey || e.metaKey) && e.altKey) {
        docKeys.push("launcher");
        e.preventDefault();
      }
    };
    document.addEventListener("keydown", onDocKey);
    try {
      // Plain typing reaches the RFB canvas.
      rfb.canvas.dispatchEvent(
        new KeyboardEvent("keydown", { key: "a", code: "KeyA", bubbles: true, cancelable: true }),
      );
      expect(rfb.canvasKeydowns).toEqual(["a"]);

      // Ctrl+Alt+K (web command launcher chord, escapeTerminal: true) intercepts
      // before the canvas and re-dispatches on document instead.
      const escapeEv = new KeyboardEvent("keydown", {
        key: "k",
        code: "KeyK",
        ctrlKey: true,
        altKey: true,
        bubbles: true,
        cancelable: true,
      });
      rfb.canvas.dispatchEvent(escapeEv);
      expect(rfb.canvasKeydowns).toEqual(["a"]);
      expect(docKeys).toEqual(["launcher"]);
      expect(escapeEv.defaultPrevented).toBe(true);
    } finally {
      document.removeEventListener("keydown", onDocKey);
    }
  });

  test("noVNC disconnect wins across a browser microtask checkpoint between close listeners", async () => {
    const el = await mountVnc(makeVncTab());
    const rfb = FakeRfb.instances[0]!;
    rfb.emitConnect();
    const socket = sockets[0]!;
    socket.onclose = () => queueMicrotask(() => rfb.emitDisconnect(false));
    socket.emitClose(1000, "");
    await new Promise((resolve) => setTimeout(resolve, 0));
    flushSync();
    expect(rfb.disconnected).toBe(false);
    expect(el.textContent).toContain("Connection closed unexpectedly");
  });

  test("an unclean close without an onclose handler reports connection loss", async () => {
    const el = await mountVnc(makeVncTab());
    const rfb = FakeRfb.instances[0]!;
    rfb.emitConnect();
    sockets[0]!.emitClose(1006, "");
    await new Promise((resolve) => setTimeout(resolve, 0));
    flushSync();
    expect(rfb.disconnected).toBe(true);
    expect(el.textContent).toContain("Connection closed unexpectedly");
  });

  test("a bare socket close disconnects and privacy hides remote names and reasons", async () => {
    const el = await mountVnc(makeVncTab());
    const rfb = FakeRfb.instances[0]!;
    rfb.emitConnect();
    rfb.dispatchEvent(new CustomEvent("desktopname", { detail: { name: "private-desktop" } }));
    flushSync();
    const panel = el.querySelector(".vnc-tab")!;
    expect(panel.getAttribute("aria-label")).toContain("private-desktop");
    privacy.enabled = true;
    flushSync();
    expect(panel.getAttribute("aria-label")).toBe("VNC");
    sockets[0]!.emitClose(4002, "private-address");
    await new Promise((resolve) => setTimeout(resolve, 0));
    flushSync();
    expect(panel.getAttribute("data-vnc-status")).toBe("disconnected");
    expect(el.textContent).not.toContain("private-address");
    privacy.enabled = false;
    flushSync();
    expect(el.textContent).toContain("private-address");
  });

  test.each([true, false])("bounds remote clipboard writes in UTF-8 bytes, viewOnly=%s", async (viewOnly) => {
    const write = vi.spyOn(desktop, "writeClipboardText").mockResolvedValue(undefined);
    await mountVnc(makeVncTab({ viewOnly }));
    const rfb = FakeRfb.instances[0]!;
    rfb.emitConnect();
    const copy = (text: string) => rfb.dispatchEvent(new CustomEvent("clipboard", { detail: { text } }));
    const limit = "\u00e9".repeat(512 * 1024);
    copy(limit + "a");
    expect(write).not.toHaveBeenCalled();
    copy(limit);
    expect(write).toHaveBeenCalledTimes(viewOnly ? 0 : 1);
  });

  test.each(["modal", "cover", "view only"])("releases the guest modifier on %s", async (owner) => {
    const el = await mountVnc(makeVncTab());
    const rfb = FakeRfb.instances[0]!;
    rfb.emitConnect();
    flushSync();
    el.querySelector<HTMLButtonElement>('[data-vnc-modifier="ctrl"]')!.click();
    if (owner === "modal") promptState.open = true;
    else if (owner === "cover") setCoverBlocking("screensaver", true);
    else (activeTabInPane(activePane()) as VncTabState).viewOnly = true;
    flushSync();
    expect(rfb.sentKeys.map((key) => key.down)).toEqual([true, false]);
  });

  async function mobileKeyboard() {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0)");
    const el = await mountVnc(makeVncTab());
    const rfb = FakeRfb.instances[0]!;
    rfb.emitConnect();
    flushSync();
    const input = el.querySelector<HTMLTextAreaElement>(".vnc-mobile-input")!;
    const shift = el.querySelector<HTMLButtonElement>('[data-vnc-modifier="shift"]')!;
    function type(text: string) {
      input.value = text;
      input.dispatchEvent(new Event("input", { bubbles: true }));
      flushSync();
    }
    return { rfb, shift, type };
  }

  const shiftDown = { keysym: XK_Shift_L, code: "ShiftLeft", down: true };
  const shiftUp = { ...shiftDown, down: false };
  function press(keysym: number, code: string | null) {
    return [true, false].map((down) => ({ keysym, code, down }));
  }

  test("soft keyboard pairs Shift only for shifted ASCII and preserves Unicode keysyms", async () => {
    const { rfb, type } = await mobileKeyboard();
    type("A!a1 \u00e9\u20ac");
    expect(rfb.sentKeys).toEqual([
      shiftDown, ...press(0x41, "KeyA"), shiftUp,
      shiftDown, ...press(0x21, "Digit1"), shiftUp,
      ...press(0x61, "KeyA"), ...press(0x31, "Digit1"), ...press(0x20, "Space"),
      ...press(0xe9, null), ...press(0x010020ac, null),
    ]);
  });

  test("soft keyboard consumes one-shot Shift once and leaves locked Shift down", async () => {
    const { rfb, shift, type } = await mobileKeyboard();
    shift.click();
    type("A!");
    expect(shift.dataset.latchMode).toBe("off");
    expect(rfb.sentKeys).toEqual([
      shiftDown, ...press(0x41, "KeyA"), shiftUp,
      shiftDown, ...press(0x21, "Digit1"), shiftUp,
    ]);
    rfb.sentKeys = [];
    shift.click();
    shift.click();
    type("A!");
    expect(shift.dataset.latchMode).toBe("locked");
    expect(rfb.sentKeys).toEqual([shiftDown, ...press(0x41, "KeyA"), ...press(0x21, "Digit1")]);
  });

  test("masks host and port in privacy mode", async () => {
    privacy.enabled = true;
    const tab = makeVncTab({ target: { kind: "tcp", host: "secret-vm.internal", port: 5909 } });
    const el = await mountVnc(tab);
    expect(el.textContent).not.toContain("secret-vm.internal");
    expect(el.textContent).toContain("Connecting to VNC");
  });

  test("detaching the client tears down noVNC even without an onclose callback", async () => {
    const el = await mountVnc(makeVncTab());
    const rfb = FakeRfb.instances[0]!;
    rfb.emitConnect();
    flushSync();
    markClientDetached();
    flushSync();
    expect(rfb.disconnected).toBe(true);
    expect(el.textContent).toContain("Session detached");
    expect(el.querySelector(".vnc-tab")?.getAttribute("data-vnc-status")).toBe("disconnected");
  });
});
