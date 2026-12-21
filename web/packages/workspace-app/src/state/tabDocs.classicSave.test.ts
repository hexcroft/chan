// @vitest-environment jsdom
//
// Controls: with both `chan.replica` and `chan.replica.sync` on, a load whose
// text no hub may hold (a draft, a file over the editable cap, CRLF text, a
// drawing, a standalone window's file) takes no hub, dials no document
// socket, and its Save writes the tab's text over the files route, as with
// both flags off. These hold with or without replica sync in the app.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

const h = vi.hoisted(() => ({ caps: { workspace: true, files: true, drafts: true, terminal: true } }));

vi.mock("./windowCaps", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./windowCaps")>()),
  windowCaps: h.caps,
}));
vi.mock("./caretIndex");

// The close controller loads the live session modules, as the store does at
// the app's start, so each load meets every session kind the app registers.
import "./closePreflight.svelte";
import { draftPath } from "../__tests__/drafts";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setFetchImpl, setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import { resetTabDocsForTests, tabDocFor } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, reloadTabFromDisk, saveTab, setTabContentByPerson } from "./tabs.svelte";

const CAP = 2097152;
const TAB = "classic-tab";
const SCENE = '{ "type": "excalidraw", "elements": [] }';

/// The URL of every socket the page dialed and every request it sent past
/// the stubbed read and write.
let dialed: string[] = [];
let fetched: string[] = [];

beforeEach(() => {
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  dialed = [];
  fetched = [];
  setFetchImpl(async (input) => {
    fetched.push(String(input));
    throw new TypeError("offline");
  });
  setSocketFactory((url) => {
    dialed.push(url);
    return { url, readyState: 0, send() {}, close() {}, onopen: null, onerror: null, onmessage: null, onclose: null } as unknown as WebSocket;
  });
});

afterEach(async () => {
  h.caps.workspace = true;
  resetTabDocsForTests();
  setSocketFactory(null);
  setFetchImpl(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
});

function answer(path: string, content: string, extra: Partial<FileResponse>): FileResponse {
  return {
    path, content, mtime: 2, mtime_ns: "2000", authority_version: 1, authority_epoch: "1".repeat(32), writable: true,
    max_editable_bytes: CAP, ...extra,
  };
}

const cases = [
  ["a draft", { path: draftPath("notes"), text: "hello\n", edited: "hello!\n" }],
  ["a file over the editable cap", { path: "notes/big.md", text: "hello\n", edited: "hello!\n", extra: { max_editable_bytes: 4 } }],
  ["a CRLF file", { path: "notes/crlf.md", text: "a\r\nb\r\n", edited: "a\r\nb!\r\n" }],
  ["a drawing in Source", { path: "boards/b.excalidraw", text: SCENE, edited: '{ "type": "excalidraw", "elements": [], "files": {} }' }],
  ["a standalone window's file", { path: "notes/a.md", text: "hello\n", edited: "hello!\n", standalone: true }],
] as const;

describe("with replica sync on, a load no hub may hold", () => {
  test.each(cases)("control: %s takes no hub and no socket, and its Save writes its text over the files route", async (_name, c) => {
    if ("standalone" in c) h.caps.workspace = false;
    resetLayout([fileTab({ id: TAB, path: c.path, content: "", saved: "", mode: "source" })]);
    vi.spyOn(api, "readStream").mockResolvedValue(answer(c.path, c.text, "extra" in c ? c.extra : {}));
    await reloadTabFromDisk(TAB);
    const doc = tabDocFor(TAB);
    const loaded = { hub: doc !== undefined && doc !== "legacy", content: readTab(TAB)!.content };
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });

    expect(setTabContentByPerson(readTab(TAB)!, c.edited)).toBe("applied");
    await saveTab(readTab(TAB)!);

    expect({
      loaded,
      writes: write.mock.calls.map((call) => [call[0], call[1]]),
      syncs: fetched.filter((url) => url.includes("/api/doc/")),
      sockets: dialed,
      saved: readTab(TAB)!.saved,
    }).toEqual({
      loaded: { hub: false, content: c.text },
      writes: [[c.path, c.edited]],
      syncs: [],
      sockets: [],
      saved: c.edited,
    });
  });
});
