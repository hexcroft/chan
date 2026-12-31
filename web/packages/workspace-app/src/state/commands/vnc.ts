// Command-catalog entries for VNC tabs: opening a new VNC tab from the
// launcher (`Open VNC...`) and acting on the focused VNC tab (reconnect,
// Ctrl+Alt+Del, paste clipboard, key bar, scale mode, view-only).

import {
  commandContext,
  onSurface,
  openChoice,
  registerCommands,
  type CommandContext,
  type CommandOption,
} from "../commands";
import { setTransientStatus, ui, uiPrompt } from "../store.svelte";
import { openVncInActivePane } from "../tabs.svelte";
import {
  findVncTab,
  pasteClipboardToVncTab,
  reconnectVncTab,
  sendVncCtrlAltDel,
  setVncScaleMode,
  toggleVncKeyBar,
  toggleVncViewOnly,
  vncConnectionState,
} from "../vnc.svelte";
import { parseVncUri } from "../../vnc/target";

function canOpenVnc(ctx: CommandContext): boolean {
  return !ctx.terminalControl;
}

function vncTabOf(ctx: CommandContext) {
  return onSurface(ctx, "vnc") ? findVncTab(ctx.activeTabId) : null;
}

function vncConnected(ctx: CommandContext): boolean {
  const tab = vncTabOf(ctx);
  return tab !== null && vncConnectionState(tab.id) === "connected";
}

function vncScaleOptions(ctx: CommandContext): CommandOption[] {
  const tab = vncTabOf(ctx);
  const current = tab?.scaleMode ?? "fit";
  return [
    {
      id: "fit",
      label: "Fit to pane",
      checked: current === "fit",
      run: () => setVncScaleMode(ctx.activeTabId, "fit"),
    },
    {
      id: "actual",
      label: "Actual size (1:1)",
      checked: current === "actual",
      run: () => setVncScaleMode(ctx.activeTabId, "actual"),
    },
  ];
}

async function promptAndOpenVnc(initial?: string): Promise<void> {
  const raw = initial?.trim() || (await uiPrompt("VNC address (vnc://127.0.0.1:5900 or vnc+unix:///path)"))?.trim();
  if (!raw) return;
  const candidate = raw.startsWith("/")
    ? "vnc+unix://" + raw
    : raw.includes("://") ? raw : `vnc://${raw}`;
  const parsed = parseVncUri(candidate);
  if (!parsed.ok) {
    ui.status = `VNC open failed: ${parsed.error}`;
    ui.statusKind = "persistent";
    return;
  }
  const opened = openVncInActivePane(parsed.target, { focus: true });
  if (opened) setTransientStatus("opened VNC tab");
}

registerCommands([
  {
    id: "app.vnc.open",
    title: "New VNC",
    category: "VNC",
    scope: "pane",
    group: "New tab",
    order: 45,
    kind: "open",
    requirement: "any",
    icon: "vnc",
    keywords: ["vnc", "new vnc connection", "remote desktop", "screen sharing", "qemu", "rfb", "connect"],
    acceptsArg: true,
    available: canOpenVnc,
    unavailableReason: (ctx) =>
      ctx.terminalControl ? "Not available in a control terminal window" : null,
    run: (arg?: string) => {
      void promptAndOpenVnc(arg);
    },
  },
  {
    id: "app.vnc.reconnect",
    title: "Reconnect VNC",
    category: "VNC",
    scope: "app",
    surface: "vnc",
    order: 0,
    requirement: "any",
    keywords: ["refresh", "connect", "retry", "vnc"],
    available: (ctx) => vncTabOf(ctx) !== null,
    run: () => reconnectVncTab(commandContext().activeTabId),
  },
  {
    id: "app.vnc.ctrlAltDel",
    title: "Send Ctrl+Alt+Del",
    category: "VNC",
    scope: "app",
    surface: "vnc",
    order: 1,
    requirement: "any",
    keywords: ["cad", "reboot", "login", "secure attention", "vnc"],
    available: (ctx) => {
      const tab = vncTabOf(ctx);
      return tab !== null && !tab.viewOnly && vncConnected(ctx);
    },
    unavailableReason: (ctx) => {
      const tab = vncTabOf(ctx);
      if (!tab) return null;
      if (tab.viewOnly) return "VNC tab is in view-only mode";
      if (!vncConnected(ctx)) return "VNC is not connected";
      return null;
    },
    run: () => sendVncCtrlAltDel(commandContext().activeTabId),
  },
  {
    id: "app.vnc.paste",
    title: "Paste clipboard to VNC",
    category: "VNC",
    scope: "app",
    surface: "vnc",
    order: 2,
    requirement: "any",
    keywords: ["clipboard", "send clipboard", "paste", "vnc"],
    available: (ctx) => {
      const tab = vncTabOf(ctx);
      return tab !== null && !tab.viewOnly && vncConnected(ctx);
    },
    unavailableReason: (ctx) => {
      const tab = vncTabOf(ctx);
      if (!tab) return null;
      if (tab.viewOnly) return "VNC tab is in view-only mode";
      if (!vncConnected(ctx)) return "VNC is not connected";
      return null;
    },
    run: () => {
      void pasteClipboardToVncTab(commandContext().activeTabId);
    },
  },
  {
    id: "app.vnc.keyBar",
    title: "Key bar",
    category: "VNC",
    scope: "app",
    surface: "vnc",
    order: 3,
    kind: "toggle",
    requirement: "any",
    keywords: ["keyboard bar", "keys", "modifiers", "toolbar", "vnc"],
    available: (ctx) => vncTabOf(ctx) !== null,
    state: (ctx) => vncTabOf(ctx)?.keyBarOpen ?? true,
    run: () => toggleVncKeyBar(commandContext().activeTabId),
  },
  {
    id: "app.vnc.scale",
    title: "Scaling",
    category: "VNC",
    scope: "app",
    surface: "vnc",
    order: 4,
    kind: "choice",
    requirement: "any",
    keywords: ["zoom", "fit", "actual size", "scale", "vnc"],
    available: (ctx) => vncTabOf(ctx) !== null,
    state: (ctx) => (vncTabOf(ctx)?.scaleMode === "actual" ? "Actual size" : "Fit to pane"),
    options: vncScaleOptions,
    run: () => openChoice("app.vnc.scale"),
  },
  {
    id: "app.vnc.viewOnly",
    title: "View only",
    category: "VNC",
    scope: "app",
    surface: "vnc",
    order: 5,
    kind: "toggle",
    requirement: "any",
    keywords: ["read only", "readonly", "observe", "vnc"],
    available: (ctx) => vncTabOf(ctx) !== null,
    state: (ctx) => vncTabOf(ctx)?.viewOnly ?? false,
    run: () => toggleVncViewOnly(commandContext().activeTabId),
  },
]);
