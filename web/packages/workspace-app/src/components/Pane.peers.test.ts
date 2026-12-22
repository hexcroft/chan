// @vitest-environment jsdom
//
// The peers pill on the tab of a pumped text: how many other windows have a caret in its live document, as its pump's socket relays them. A window's other attachments count once, this window's own count for nothing, and the pill goes when the last peer's caret goes. The pump runs over a fake document socket behind the transport's factory.

import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../state/caretIndex");

import Pane from "./Pane.svelte";
import { blank, goLive, installDocSockets, lastDocSocket, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, resetLayout } from "../__tests__/tabs";
import { sessionWindowId } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { setNotifyHandler } from "../state/notify.svelte";
import { resetTabDocsForTests } from "../state/tabDocs.svelte";
import { cancelPaneMode, clearRecentlyClosedTabsForTest, layout, type LeafNode } from "../state/tabs.svelte";

class TestResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}
globalThis.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);
Element.prototype.scrollIntoView = () => {};
Object.defineProperty(window, "matchMedia", {
  configurable: true,
  value: (query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener() {},
    removeEventListener() {},
    addListener() {},
    removeListener() {},
    dispatchEvent: () => false,
  }),
});
HTMLCanvasElement.prototype.getContext = (() => ({})) as unknown as typeof HTMLCanvasElement.prototype.getContext;

const TAB = "pumped-tab";

const mounted: Array<Record<string, unknown>> = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  setNotifyHandler(() => {});
  installDocSockets();
});

afterEach(async () => {
  for (const app of mounted.splice(0)) unmount(app);
  document.body.innerHTML = "";
  cancelPaneMode();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  flushSync();
  await turns();
}

/// The pane of a pumped tab of "hello\n" whose socket is live.
async function pumpedPane(): Promise<HTMLElement> {
  const pane = resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  goLive();
  cancelPaneMode();
  const target = document.body.appendChild(document.createElement("div"));
  mounted.push(mount(Pane, { target, props: { pane: layout.nodes[pane.id] as LeafNode } }));
  await settle();
  return target;
}

/// What the tab's peers pill says, or null where it shows none.
function pill(target: HTMLElement): string | null {
  return target.querySelector(".peers-pill")?.textContent ?? null;
}

async function deliver(...frames: unknown[]): Promise<void> {
  lastDocSocket().deliver(...frames);
  await settle();
}

describe("a pumped tab's peers pill", () => {
  test("counts the other windows with a caret in the live document, until the last one goes", async () => {
    const target = await pumpedPane();
    const before = pill(target);
    await deliver(
      { type: "cursor", id: 7, w: "peer-a", anchor: 0, head: 0, version: 1 },
      { type: "cursor", id: 8, w: "peer-a", anchor: 2, head: 2, version: 1 },
      { type: "cursor", id: 9, w: sessionWindowId(), anchor: 1, head: 1, version: 1 },
    );
    const one = pill(target);
    await deliver({ type: "cursor", id: 10, w: "peer-b", anchor: 3, head: 3, version: 1 });
    const two = pill(target);
    await deliver({ type: "cursor-gone", id: 7 }, { type: "cursor-gone", id: 10 });
    const stillOne = pill(target);
    await deliver({ type: "cursor-gone", id: 8 });

    expect({ before, one, two, stillOne, after: pill(target) }).toEqual({ before: null, one: "1", two: "2", stillOne: "1", after: null });
  });
});
