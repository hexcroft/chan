// Live VNC tabs are drawn once, above the pane tree, keyed by tab id
// (`components/VncTabs.svelte`), and each tab's element is docked into the VNC
// layer of the pane that holds it (`components/Pane.svelte`). Splitting a pane
// or moving a VNC tab between panes/sides relocates the DOM node intact so the
// active RFB WebSocket and framebuffer survive without reconnecting.

import { untrack } from "svelte";
import type { Attachment } from "svelte/attachments";

import {
  allPaneTabs,
  paneActiveTabId,
  paneSide,
  paneTabs,
  type LayoutState,
  type PaneSide,
  type VncTab,
} from "./tabs.svelte";

export type VncPlacement = {
  tab: VncTab;
  paneId: string;
  side: PaneSide;
  active: boolean;
  focused: boolean;
};

export function vncPlacements(view: LayoutState, navigating: boolean): VncPlacement[] {
  const placements: VncPlacement[] = [];
  const drawnIn = new Map<string, string>();
  const walk = (nodeId: string): void => {
    const node = view.nodes[nodeId];
    if (!node) return;
    if (node.kind === "split") {
      walk(node.a);
      walk(node.b);
      return;
    }
    const visibleSide = paneSide(node);
    const visibleIds = new Set(paneTabs(node, visibleSide).map((tab) => tab.id));
    const activeId = paneActiveTabId(node, visibleSide);
    const sideBIds = new Set(paneTabs(node, "b").map((tab) => tab.id));
    for (const tab of allPaneTabs(node)) {
      if (tab.kind !== "vnc") continue;
      const drawnPane = drawnIn.get(tab.id);
      if (drawnPane !== undefined) {
        if (drawnPane !== node.id) {
          console.warn(
            `[chan] panes ${drawnPane} and ${node.id} both list VNC tab ${tab.id}; drawing the first copy`,
          );
        }
        continue;
      }
      drawnIn.set(tab.id, node.id);
      const active = !navigating && tab.id === activeId && visibleIds.has(tab.id);
      placements.push({
        tab,
        paneId: node.id,
        side: sideBIds.has(tab.id) ? "b" : "a",
        active,
        focused: active && view.activePaneId === node.id,
      });
    }
  };
  walk(view.rootId);
  return placements;
}

const layers = $state<Record<string, HTMLElement>>({});
const docked = $state<Record<string, true>>({});

export function vncLayer(paneId: string): Attachment<HTMLElement> {
  return (node) => {
    layers[paneId] = node;
    return () => {
      if (layers[paneId] === node) delete layers[paneId];
    };
  };
}

export function dockVnc(tabId: string, paneId: () => string | undefined): Attachment<HTMLElement> {
  return (node) => {
    $effect(() => {
      const id = paneId();
      const layer = id === undefined ? undefined : layers[id];
      if (!layer || node.parentElement === layer) return;
      layer.append(node);
      untrack(() => {
        if (!docked[tabId]) docked[tabId] = true;
      });
    });
    return () => {
      node.remove();
      delete docked[tabId];
    };
  };
}

export function vncDocked(tabId: string): boolean {
  return docked[tabId] === true;
}
