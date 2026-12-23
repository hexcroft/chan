// @vitest-environment jsdom
//
// A tab that holds a hub has its text written through the hub alone, whatever pump the hub has. A reseed the hub refused lets its pump go and leaves the hub holding the tab, which then saves classically; none of the classic routes that write a tab's text from a file's answer (a sibling's save, a save's own strip, a conflict's answer) writes the tab's text beside the hub. Through the real tab, registry and sync modules, with the document socket a fake behind the transport's factory.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { answer, blank, goLive, installDocSockets, load, PATH } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { editorToolsPrefs } from "./editorTools.svelte";
import type { Mirror } from "./replica/mirror";
import { pumpFor, resetTabDocsForTests, tabDocFor } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  conflictDialog,
  dismissConflict,
  reloadConflictedTab,
  saveTab,
  setTabContentByPerson,
} from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "hub-tab";
const OTHER = "classic-tab";

beforeEach(() => {
  vi.useFakeTimers();
  installDocSockets();
});

afterEach(async () => {
  dismissConflict();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  editorToolsPrefs.stripTrailingWhitespaceOnSave = false;
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

/// The tab's hub over `text`, with no pump bound: its load bound one, and a reload whose reseed the hub refused let it go.
async function hubWithoutPump(text: string): Promise<Mirror> {
  await load(TAB, text);
  const hub = tabDocFor(TAB) as Mirror;
  expect({ hub: typeof hub, pump: pumpFor(TAB) !== undefined }, "the load left a hub and bound a pump").toEqual({ hub: "object", pump: true });
  goLive();
  vi.spyOn(hub, "install").mockReturnValueOnce("refused");
  await load(TAB, "disk text\n");
  expect({ hub: tabDocFor(TAB) === hub, pump: pumpFor(TAB) === undefined, text: hub.text() }).toEqual({ hub: true, pump: true, text });
  return hub;
}

/// What the tab and its hub hold.
function held(hub: Mirror) {
  const t = readTab(TAB)!;
  return { content: t.content, text: hub.text(), saved: t.saved, hub: tabDocFor(TAB) === hub };
}

describe("a tab whose hub's pump let go", () => {
  test("keeps its text through a save of another tab of its file: the file's text reaches its saved text alone", async () => {
    localStorage.setItem("chan.docsync", "0");
    resetLayout([blank(OTHER), blank(TAB)]);
    await load(OTHER, "hello\n");
    localStorage.removeItem("chan.docsync");
    const hub = await hubWithoutPump("hello\n");
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
    expect(setTabContentByPerson(readTab(OTHER)!, "other text\n")).toBe("applied");

    await saveTab(readTab(OTHER)!);

    expect({ writes: write.mock.calls.map((call) => call[1]), ...held(hub) })
      .toEqual({ writes: ["other text\n"], content: "hello\n", text: "hello\n", saved: "other text\n", hub: true });
  });

  test("keeps its whitespace through its own save that strips: the file takes the stripped text, and the tab and its hub hold what they held", async () => {
    editorToolsPrefs.stripTrailingWhitespaceOnSave = true;
    resetLayout([blank(TAB)]);
    const hub = await hubWithoutPump("hello\n");
    expect(setTabContentByPerson(readTab(TAB)!, "hello  \n")).toBe("applied");
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });

    await saveTab(readTab(TAB)!);

    expect({ writes: write.mock.calls.map((call) => call[1]), ...held(hub) })
      .toEqual({ writes: ["hello\n"], content: "hello  \n", text: "hello  \n", saved: "hello\n", hub: true });
  });

  test("keeps its text through a conflict's Reload: the answer reaches its saved text alone", async () => {
    resetLayout([blank(TAB)]);
    const hub = await hubWithoutPump("hello\n");
    Object.assign(readTab(TAB)!, { diskConflicted: true, diskConflictMtimeNs: "200", diskConflictSide: "side@200" });
    Object.assign(conflictDialog, {
      open: true, kind: "classic", tabId: TAB, path: PATH, currentMtime: 2, currentMtimeNs: "2000",
      currentAuthorityVersion: 1, currentAuthorityEpoch: readTab(TAB)!.authorityEpoch, diskConflicted: true,
    });
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(PATH, "theirs\n", { authority_version: 2, disk_conflicted: false }));

    await reloadConflictedTab();

    expect({ conflicted: readTab(TAB)!.diskConflicted, ...held(hub) })
      .toEqual({ conflicted: false, content: "hello\n", text: "hello\n", saved: "theirs\n", hub: true });
  });
});
