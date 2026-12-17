// @vitest-environment jsdom
//
// A file tab's lifetime id names one open life of the tab. The recovery copy
// and the close bookkeeping are keyed by it, so a move that loses it orphans
// the copy of a tab still open, and a new life that inherits it takes over
// the copy and bookkeeping of a life that has ended.

import { afterEach, describe, expect, test, vi } from "vitest";

import { api } from "../api/client";
import {
  allPaneTabs,
  cancelPaneMode,
  clearRecentlyClosedTabsForTest,
  closeTab,
  commitPaneMode,
  detachTabToPaneEdge,
  enterPaneMode,
  layout,
  moveActiveTabToSide,
  moveTab,
  openInPane,
  paneMode,
  paneModeSwapWith,
  reopenClosedTab,
  reorderTab,
  restoreLayout,
  serializeLayout,
  splitPane,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { fileTab, resetLayout } from "../__tests__/tabs";

afterEach(() => {
  cancelPaneMode();
  clearRecentlyClosedTabsForTest();
  resetLayout([]);
  vi.restoreAllMocks();
});

/// Every file tab the layout holds, with the pane holding it, read from the
/// layout so a move's copy is what is read.
function fileTabsInLayout(): { paneId: string; tab: FileTab }[] {
  const out: { paneId: string; tab: FileTab }[] = [];
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const tab of allPaneTabs(node)) {
      if (tab.kind === "file") out.push({ paneId: node.id, tab });
    }
  }
  return out;
}

function liveFileTab(tabId: string): { paneId: string; tab: FileTab } {
  const found = fileTabsInLayout().find((entry) => entry.tab.id === tabId);
  if (!found) throw new Error(`no file tab ${tabId} in the layout`);
  return found;
}

function leaf(paneId: string): LeafNode {
  const node = layout.nodes[paneId];
  if (node?.kind !== "leaf") throw new Error(`no leaf ${paneId}`);
  return node;
}

/// A file read that answers at once with the path's own text, so a load an
/// open or a restore starts settles inside the test that started it.
function answerReads(): void {
  vi.spyOn(api, "readStream").mockImplementation(async (path: string) => ({
    path,
    content: `# ${path}\n`,
    mtime: 1,
    mtime_ns: "1000000000",
    writable: true,
  }));
}

async function loadsSettled(): Promise<void> {
  await vi.waitFor(() => {
    expect(fileTabsInLayout().every(({ tab }) => !tab.loading)).toBe(true);
  });
}

describe("a move keeps the tab's lifetime", () => {
  test("a reorder within the pane", () => {
    const a = fileTab({ id: "file-a", path: "notes/a.md" });
    const b = fileTab({ id: "file-b", path: "notes/b.md" });
    const pane = resetLayout([a, b]);

    reorderTab(pane.id, a.id, 1);

    expect(leaf(pane.id).tabs.map((tab) => tab.id)).toEqual([b.id, a.id]);
    expect(liveFileTab(a.id).tab.tabLifetimeId).toBe(a.tabLifetimeId);
  });

  test("a move to another pane", () => {
    const a = fileTab({ id: "file-a", path: "notes/a.md" });
    const b = fileTab({ id: "file-b", path: "notes/b.md" });
    const left = resetLayout([a, b]);
    const rightId = splitPane(left.id, "row", "after");
    if (!rightId) throw new Error("split refused");

    moveTab(left.id, a.id, rightId);

    const moved = liveFileTab(a.id);
    expect(moved.paneId).toBe(rightId);
    expect(moved.tab.tabLifetimeId).toBe(a.tabLifetimeId);
  });

  test("a move to the pane's other side", () => {
    const a = fileTab({ id: "file-a", path: "notes/a.md" });
    const b = fileTab({ id: "file-b", path: "notes/b.md" });
    const pane = resetLayout([a, b]);
    pane.activeTabId = b.id;

    expect(moveActiveTabToSide("b")).toBe(true);

    expect(leaf(pane.id).bTabs?.map((tab) => tab.id)).toEqual([b.id]);
    expect(liveFileTab(b.id).tab.tabLifetimeId).toBe(b.tabLifetimeId);
  });

  test("a detach to a pane edge", () => {
    const a = fileTab({ id: "file-a", path: "notes/a.md" });
    const b = fileTab({ id: "file-b", path: "notes/b.md" });
    const pane = resetLayout([a, b]);

    detachTabToPaneEdge(pane.id, b.id, pane.id, "right");

    const moved = liveFileTab(b.id);
    expect(moved.paneId).not.toBe(pane.id);
    expect(moved.tab.tabLifetimeId).toBe(b.tabLifetimeId);
  });

  test("a Hybrid Nav commit that moves the tab to another pane", () => {
    const a = fileTab({ id: "file-a", path: "notes/a.md" });
    const b = fileTab({ id: "file-b", path: "notes/b.md" });
    const left = resetLayout([a]);
    const rightId = splitPane(left.id, "row", "after");
    if (!rightId) throw new Error("split refused");
    leaf(rightId).tabs = [b];
    leaf(rightId).activeTabId = b.id;

    enterPaneMode();
    paneModeSwapWith(left.id, rightId);
    commitPaneMode();

    expect(paneMode.active).toBe(false);
    expect(liveFileTab(a.id).paneId).toBe(rightId);
    expect(liveFileTab(b.id).paneId).toBe(left.id);
    expect(liveFileTab(a.id).tab.tabLifetimeId).toBe(a.tabLifetimeId);
    expect(liveFileTab(b.id).tab.tabLifetimeId).toBe(b.tabLifetimeId);
  });
});

describe("a new life mints a new lifetime", () => {
  test("a reopen that takes the closed tab's id back", async () => {
    const a = fileTab({ id: "file-a", path: "notes/a.md", content: "unsaved" });
    const pane = resetLayout([a]);

    await closeTab(pane.id, a.id, { force: true });
    expect(fileTabsInLayout()).toEqual([]);
    expect(reopenClosedTab()).toBe(true);

    const reopened = liveFileTab(a.id).tab;
    // The id is free, so the reopen takes it back: only the lifetime tells
    // the two lives apart.
    expect(reopened.id).toBe(a.id);
    expect(reopened.content).toBe("unsaved");
    expect(reopened.tabLifetimeId).toEqual(expect.any(String));
    expect(reopened.tabLifetimeId).not.toBe("");
    expect(reopened.tabLifetimeId).not.toBe(a.tabLifetimeId);
  });

  test("a restore from a saved layout, which does not hold the lifetime", async () => {
    answerReads();
    const a = fileTab({ id: "file-a", path: "notes/a.md" });
    resetLayout([a]);
    const snapshot = serializeLayout({ terminalSessions: true });
    expect(snapshot).not.toBeNull();
    expect(JSON.stringify(snapshot)).not.toContain(a.tabLifetimeId);

    await restoreLayout(snapshot!);
    await loadsSettled();
    const first = fileTabsInLayout().map(({ tab }) => tab);
    await restoreLayout(snapshot!);
    await loadsSettled();
    const second = fileTabsInLayout().map(({ tab }) => tab);

    expect(first.map((tab) => tab.path)).toEqual([a.path]);
    expect(second.map((tab) => tab.path)).toEqual([a.path]);
    expect(first[0]!.tabLifetimeId).toEqual(expect.any(String));
    expect(first[0]!.tabLifetimeId).not.toBe("");
    expect(first[0]!.tabLifetimeId).not.toBe(a.tabLifetimeId);
    expect(second[0]!.tabLifetimeId).not.toBe(first[0]!.tabLifetimeId);
  });

  test("two opens of one path, one in each pane", async () => {
    answerReads();
    const left = resetLayout([]);
    const rightId = splitPane(left.id, "row", "after");
    if (!rightId) throw new Error("split refused");

    await openInPane(left.id, "notes/same.md");
    await openInPane(rightId, "notes/same.md");
    await loadsSettled();

    const opened = fileTabsInLayout();
    expect(opened.map(({ paneId }) => paneId).sort()).toEqual([left.id, rightId].sort());
    expect(opened.map(({ tab }) => tab.path)).toEqual(["notes/same.md", "notes/same.md"]);
    const [one, other] = opened.map(({ tab }) => tab.tabLifetimeId);
    expect(one).toEqual(expect.any(String));
    expect(other).toEqual(expect.any(String));
    expect(one).not.toBe(other);
  });
});
