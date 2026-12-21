// @vitest-environment jsdom
//
// A tab dropped from another window while a close holds the close barrier
// over the receiving pane. The drop is claimed (`preventDefault`, whose
// "move" effect tells the source window to let its tab go) only when this
// window took the tab in, so a refused drop leaves the tab, or the live
// terminal and its shell, in the window it came from. A drop on a pane the
// barrier does not cover goes on.

import { mount, tick, unmount } from "svelte";
import { afterEach, describe, expect, test, vi } from "vitest";

import Pane from "./Pane.svelte";
import { api } from "../api/client";
import { closeBarrierOp, lowerCloseBarrier, raiseCloseBarrier } from "../state/closeBarrier.svelte";
import { cancelPaneMode, layout, type LeafNode, type Tab, type TerminalTab } from "../state/tabs.svelte";
import { fileTab, terminalTab } from "../__tests__/tabs";

const CROSS_TAB_MIME = "application/x-chan-tab+json";
const OP = "op-close";
const SOURCE_PANE = "pane-from";
const TARGET_PANE = "pane-to";
const mounted: Array<Record<string, unknown>> = [];

class TestResizeObserver {
  observe() {}
  disconnect() {}
}

globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
globalThis.matchMedia = ((query: string) => ({
  matches: false,
  media: query,
  onchange: null,
  addEventListener() {},
  removeEventListener() {},
  addListener() {},
  removeListener() {},
  dispatchEvent: () => false,
})) as unknown as typeof matchMedia;
globalThis.requestAnimationFrame ??= ((callback: FrameRequestCallback) =>
  window.setTimeout(() => callback(performance.now()), 0)) as unknown as typeof requestAnimationFrame;
globalThis.cancelAnimationFrame ??= ((handle: number) => window.clearTimeout(handle)) as typeof cancelAnimationFrame;
HTMLCanvasElement.prototype.getContext = (() => ({})) as unknown as typeof HTMLCanvasElement.prototype.getContext;

afterEach(async () => {
  const op = closeBarrierOp();
  if (op !== null) lowerCloseBarrier(op);
  for (const component of mounted.splice(0)) await unmount(component);
  document.body.innerHTML = "";
  cancelPaneMode();
  vi.restoreAllMocks();
});

class FakeDataTransfer {
  store = new Map<string, string>();
  effectAllowed = "";
  dropEffect = "";
  setData(type: string, value: string): void {
    this.store.set(type, value);
  }
  getData(type: string): string {
    return this.store.get(type) ?? "";
  }
  get types(): string[] {
    return [...this.store.keys()];
  }
  setDragImage(): void {}
}

/// Mounts `pane` as the window's only pane.
async function renderPane(pane: LeafNode): Promise<HTMLElement> {
  layout.rootId = pane.id;
  layout.activePaneId = pane.id;
  layout.nodes = { [pane.id]: pane };
  layout.focusColor = "blue";
  cancelPaneMode();
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(Pane, { target, props: { pane: layout.nodes[pane.id] as LeafNode } }));
  await tick();
  return target;
}

/// The sending window's half: the app's own dragstart on a pane holding
/// `tab`, and what it put on the transfer.
async function dragFromAnotherWindow(tab: Tab): Promise<FakeDataTransfer> {
  const from = await renderPane({ kind: "leaf", id: SOURCE_PANE, tabs: [tab], activeTabId: tab.id });
  const dt = new FakeDataTransfer();
  const start = new Event("dragstart", { bubbles: true }) as DragEvent;
  Object.defineProperty(start, "dataTransfer", { value: dt });
  from.querySelector<HTMLElement>('[draggable="true"]')!.dispatchEvent(start);
  expect(dt.getData(CROSS_TAB_MIME), "the drag carries a cross-window payload").not.toBe("");
  for (const component of mounted.splice(0)) await unmount(component);
  document.body.innerHTML = "";
  return dt;
}

/// The receiving window's half: an empty pane, holding none of the sending
/// window's panes, takes the drop on its tab strip under `raise`. Answers
/// whether it claimed the drop and what the pane then holds.
async function dropInto(dt: FakeDataTransfer, raise: () => void): Promise<{ claimed: boolean; pane: () => Tab[] }> {
  const to = await renderPane({ kind: "leaf", id: TARGET_PANE, tabs: [], activeTabId: null });
  raise();
  const drop = new Event("drop", { bubbles: true, cancelable: true }) as DragEvent;
  Object.defineProperty(drop, "dataTransfer", { value: dt });
  to.querySelector<HTMLElement>(".tabs")!.dispatchEvent(drop);
  await tick();
  return { claimed: drop.defaultPrevented, pane: () => (layout.nodes[TARGET_PANE] as LeafNode).tabs };
}

const overTarget = () =>
  raiseCloseBarrier(OP, { kind: "targets", lifetimes: new Set(), panes: new Set([TARGET_PANE]) });
const overAnotherPane = () =>
  raiseCloseBarrier(OP, { kind: "targets", lifetimes: new Set(), panes: new Set(["pane-elsewhere"]) });

describe("a live terminal dropped from another window", () => {
  const live = () => terminalTab({ id: "term-live", title: "worker", terminalSessionId: "sess-live" });

  test("is not claimed, and attaches nothing, while a close holds the barrier over the pane", async () => {
    const { claimed, pane } = await dropInto(await dragFromAnotherWindow(live()), overTarget);

    expect({ claimed, tabs: pane().length }).toEqual({ claimed: false, tabs: 0 });
  });

  test("is claimed and attaches to its session while a close holds the barrier over another pane", async () => {
    const { claimed, pane } = await dropInto(await dragFromAnotherWindow(live()), overAnotherPane);

    expect({ claimed, sessions: pane().map((t) => (t as TerminalTab).terminalSessionId) }).toEqual({
      claimed: true,
      sessions: ["sess-live"],
    });
  });
});

describe("a file tab dropped from another window", () => {
  function serveFile() {
    return vi.spyOn(api, "readStream").mockResolvedValue({
      path: "notes/moved.md",
      content: "# Moved\n",
      mtime: 5,
      writable: true,
    });
  }

  test("is not claimed, and opens nothing, while a close holds the barrier over the pane", async () => {
    const dt = await dragFromAnotherWindow(fileTab({ path: "notes/moved.md", mode: "source" }));
    const read = serveFile();
    const { claimed, pane } = await dropInto(dt, overTarget);
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect({ claimed, tabs: pane().length, reads: read.mock.calls.length }).toEqual({ claimed: false, tabs: 0, reads: 0 });
  });

  test("is claimed and opens while a close holds the barrier over another pane", async () => {
    const dt = await dragFromAnotherWindow(fileTab({ path: "notes/moved.md", mode: "source" }));
    serveFile();
    const { claimed, pane } = await dropInto(dt, overAnotherPane);
    await vi.waitFor(() => expect(pane()).toHaveLength(1));

    expect({ claimed, path: pane().map((t) => (t.kind === "file" ? t.path : t.kind)) }).toEqual({
      claimed: true,
      path: ["notes/moved.md"],
    });
  });
});
