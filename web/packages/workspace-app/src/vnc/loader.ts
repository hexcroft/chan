// Lazy loader and public-API typing for `@novnc/novnc` (`core/rfb.js`).
//
// Only the documented public surface (`docs/API.md`) is typed and touched so
// noVNC stays in its own lazy chunk (zero initial-boot cost for windows that
// never open a VNC tab) and tests can swap in a deterministic fake RFB class.

export type VncRfbOptions = {
  shared?: boolean;
  credentials?: {
    username?: string;
    password?: string;
    target?: string;
  };
  wsProtocols?: string[];
};

export interface VncRfbInstance {
  background: string;
  scaleViewport: boolean;
  clipViewport: boolean;
  dragViewport: boolean;
  resizeSession: boolean;
  viewOnly: boolean;
  focusOnClick: boolean;
  addEventListener(type: string, listener: EventListener): void;
  removeEventListener(type: string, listener: EventListener): void;
  focus(options?: FocusOptions): void;
  blur(): void;
  disconnect(): void;
  sendCredentials(credentials: { username?: string; password?: string; target?: string }): void;
  sendCtrlAltDel(): void;
  sendKey(keysym: number, code?: string | null, down?: boolean): void;
  clipboardPasteFrom(text: string): void;
}

export type VncRfbConstructor = new (
  target: HTMLElement,
  urlOrChannel: string | WebSocket,
  options?: VncRfbOptions,
) => VncRfbInstance;

type Loader = () => Promise<VncRfbConstructor>;

const defaultLoader: Loader = async () => {
  const mod = (await import("@novnc/novnc")) as { default: VncRfbConstructor };
  return mod.default;
};

let loader: Loader = defaultLoader;

/// Load the `@novnc/novnc` `RFB` constructor lazily.
export function loadVncRfb(): Promise<VncRfbConstructor> {
  return loader();
}

/// Test seam: replace the RFB constructor loader (pass `null` to restore).
export function setVncRfbLoaderForTests(custom: Loader | null): void {
  loader = custom ?? defaultLoader;
}
