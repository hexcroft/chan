// @vitest-environment jsdom
//
// The close of a pumped tab that read its file empty and holds nothing else, whose empty-only delete the files route refuses with 503 `path_busy`. The pump has let go of its live socket by the time the delete is sent, the delete is sent once and not again, no socket is dialed after it, the tab closes, and the status line says the path is busy. Through the real tab, registry, offers and sync modules in a page with Web Locks, with the files route answered by hand.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

import { flushSync } from "svelte";
import { afterEach, beforeEach, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { installRecovery } from "../__tests__/recoveryStorage";
import { blank, docSockets, goLive, installDocSockets, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { setNotifyHandler } from "./notify.svelte";
// The store installs its own notify handler as it loads, which a close can load it for: loaded first, the handler the test installs is the one that hears the close.
import "./store.svelte";
import { replicaReadingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, closeTab } from "./tabs.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "empty-tab";
const PATH = "notes/a.md";

let notes: string[] = [];
let stopRecovery = (): void => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
  stopRecovery = installRecovery();
});

afterEach(async () => {
  stopRecovery();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  await settleLocks(10);
  flushSync();
  await turns();
}

test("a pumped tab's empty-only delete refused as path_busy: the socket is let go first, one delete, no redial, the tab closes and the line says the path is busy", async () => {
  resetLayout([blank(TAB, PATH)]);
  await load(TAB, "");
  await settle();
  const socket = goLive();
  await settle();
  expect(replicaReadingOf(readTab(TAB)!)?.status, "the pumped tab reads saved").toBe("saved");
  const socketsBefore = docSockets.length;
  let closedAtDelete: boolean | null = null;
  const remove = vi.spyOn(api, "remove").mockImplementation(async () => {
    closedAtDelete = socket.closed;
    throw new ApiError(503, "path busy", { code: "path_busy" });
  });

  await closeTab("pane-test", TAB);
  await settle();
  await vi.advanceTimersByTimeAsync(30_000);
  await settle();

  expect({
    deletes: remove.mock.calls, closedAtDelete, dialed: docSockets.length - socketsBefore, open: readTab(TAB) !== undefined, notes,
  }).toEqual({
    deletes: [[PATH, { ifEmpty: true }]],
    closedAtDelete: true,
    dialed: 0,
    open: false,
    notes: ["Closed a.md without deleting the file: the path is busy"],
  });
});
