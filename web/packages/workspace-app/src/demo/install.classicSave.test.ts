// @vitest-environment jsdom
//
// A tab over the demo workspace is classic. The demo speaks no document protocol (its document socket never answers and it has no sync route), so its reads name no cap on editable text: a load gives the tab no hub and no pump, nothing dials a document socket, and a Save is one whole-text write that lands in the demo's store. A workspace installed with a cap names it on every read, and a load then takes live sync as it does from a server. Through the real client, tab, registry and sync modules, the sync module loaded as the app's own graph loads it.

import { afterEach, expect, test, vi } from "vitest";

vi.mock("../state/caretIndex");

import "../state/docSyncReplica.svelte";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { pumpFor, resetTabDocsForTests, tabDocFor } from "../state/tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, reloadTabFromDisk, saveTab, setTabContentByPerson } from "../state/tabs.svelte";
import type { MockWorkspaceData } from "./data";
import { installDemoWorkspace, uninstallDemoWorkspace } from "./install";
import { demoSocketFactory } from "./socket";
import { DEMO_MAX_EDITABLE_BYTES } from "./store";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "demo-tab";
const PATH = "README.md";
const DATA: MockWorkspaceData = {
  metadata: { workspaceRoot: "demo", label: "demo", generatedAt: 1_700_000_000_000, fileCount: 1, textCount: 1 },
  files: [{ path: PATH, kind: "document", size: 5, mtime: 100, content: "hello" }],
};

/// The URL of every document socket and sync request the page dialed.
let dialed: string[] = [];

afterEach(async () => {
  resetTabDocsForTests();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  uninstallDemoWorkspace();
  vi.restoreAllMocks();
  localStorage.clear();
});

/// Installs the demo workspace, recording the document sockets dialed, and loads its one file into a tab.
async function loadFromDemo(opts: Parameters<typeof installDemoWorkspace>[1] = {}) {
  const store = installDemoWorkspace(DATA, opts);
  dialed = [];
  setSocketFactory((url) => {
    if (url.includes("/api/doc/")) dialed.push(new URL(url, "http://demo").pathname);
    return demoSocketFactory(url);
  });
  resetLayout([fileTab({ id: TAB, path: PATH, content: "", saved: "", mode: "source" })]);
  await reloadTabFromDisk(TAB);
  return store;
}

function held() {
  const doc = tabDocFor(TAB);
  return { doc: doc === undefined || doc === "legacy" ? doc : "hub", pump: pumpFor(TAB) !== undefined, dialed, content: readTab(TAB)!.content };
}

test("a file loaded from the demo is a legacy tab that dials no document socket, and its Save lands in the demo's store as the tab's whole text", async () => {
  const store = await loadFromDemo();
  const loaded = held();

  expect(setTabContentByPerson(readTab(TAB)!, "hello, demo")).toBe("applied");
  await saveTab(readTab(TAB)!);

  expect({ loaded, stored: store.read(PATH)?.content, saved: readTab(TAB)!.saved, dialed }).toEqual({
    loaded: { doc: "legacy", pump: false, dialed: [], content: "hello" },
    stored: "hello, demo",
    saved: "hello, demo",
    dialed: [],
  });
});

test("a file loaded from a demo installed with a cap on editable text takes a hub and a pump, which dials the document socket", async () => {
  await loadFromDemo({ editableCap: DEMO_MAX_EDITABLE_BYTES });

  expect(held()).toEqual({ doc: "hub", pump: true, dialed: ["/api/doc/ws"], content: "hello" });
});
