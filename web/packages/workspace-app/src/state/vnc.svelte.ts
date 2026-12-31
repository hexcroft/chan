// Live VNC controller registry and transient per-tab connection status.
//
// Command-catalog actions and tab menus invoke operations on the focused VNC
// tab through this registry without holding references to DOM nodes or RFB
// instances inside `tabs.svelte.ts`.

import { SvelteMap } from "svelte/reactivity";
import { allPaneTabs, layout, type VncTab } from "./tabs.svelte";

export type VncConnectionState = "connecting" | "auth" | "connected" | "disconnected";

export type VncController = {
  reconnect: () => void;
  disconnect: () => void;
  sendCtrlAltDel: () => void;
  pasteClipboard: () => Promise<void>;
};

const controllers = new Map<string, VncController>();
const connectionStates = new SvelteMap<string, VncConnectionState>();

export function registerVncController(tabId: string, controller: VncController): () => void {
  controllers.set(tabId, controller);
  return () => {
    if (controllers.get(tabId) === controller) controllers.delete(tabId);
    connectionStates.delete(tabId);
  };
}

export function setVncConnectionState(tabId: string, state: VncConnectionState): void {
  connectionStates.set(tabId, state);
}

export function vncConnectionState(tabId: string | null): VncConnectionState {
  if (!tabId) return "disconnected";
  return connectionStates.get(tabId) ?? "disconnected";
}

export function findVncTab(tabId: string | null): VncTab | null {
  if (!tabId) return null;
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const tab of allPaneTabs(node)) {
      if (tab.kind === "vnc" && tab.id === tabId) return tab;
    }
  }
  return null;
}

export function reconnectVncTab(tabId: string | null): void {
  if (!tabId) return;
  controllers.get(tabId)?.reconnect();
}

export function sendVncCtrlAltDel(tabId: string | null): void {
  if (!tabId) return;
  controllers.get(tabId)?.sendCtrlAltDel();
}

export function pasteClipboardToVncTab(tabId: string | null): Promise<void> {
  if (!tabId) return Promise.resolve();
  return controllers.get(tabId)?.pasteClipboard() ?? Promise.resolve();
}

export function setVncScaleMode(tabId: string | null, scaleMode: "fit" | "actual"): void {
  const tab = findVncTab(tabId);
  if (!tab) return;
  tab.scaleMode = scaleMode;
}

export function toggleVncViewOnly(tabId: string | null): void {
  const tab = findVncTab(tabId);
  if (!tab) return;
  tab.viewOnly = !tab.viewOnly;
}

export function toggleVncKeyBar(tabId: string | null): void {
  const tab = findVncTab(tabId);
  if (!tab) return;
  tab.keyBarOpen = !tab.keyBarOpen;
}
