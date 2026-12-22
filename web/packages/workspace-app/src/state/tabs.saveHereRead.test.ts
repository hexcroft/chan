// @vitest-environment jsdom
//
// The one read of the path a Save here of a pumped tab makes once its create has answered, been refused as taken or lost its answer: the read of the reload that verifies the file. Through the real tab, registry and sync modules in a page with Web Locks. What that read finds is the whole outcome: a file, verified against T; no file, which leaves the tab missing as it was with T and its copy; or a failure, named once, by the Save here alone. Nothing else reads the path, so nothing can find a file there that the reload then does not.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { L2 } from "../__tests__/replicaPump";
import { answer, blank, docSockets, goLive, installDocSockets, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { storedCopies } from "../__tests__/recoveryStorage";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import { setNotifyHandler } from "./notify.svelte";
import { installRecoveryCopies, needsCopy } from "./recoveryCopies.svelte";
import { hubFor, pumpFor, replicaReadingOf, resetTabDocsForTests, retireTabDoc } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  holdsUnsavedText,
  markTabFileMissing,
  rekeyTabsForRename,
  saveMissingReplicaHere,
  saveTab,
  setTabContentByPerson,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const T = "hello!\n";

let stop: () => void = () => {};
let notes: string[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  workspace.info = { root: "/w", label: "w" } as never;
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
  stop = installRecoveryCopies();
  resetLayout([blank(TAB)]);
});

afterEach(async () => {
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
  setNotifyHandler(() => {});
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  await settleLocks(10);
  flushSync();
  await turns();
}

/// The tab live over "hello\n", edited to T with the push unanswered, then told by its pump that its file is gone.
async function gone(): Promise<void> {
  await load(TAB, "hello\n");
  await settle();
  goLive();
  await settle();
  expect(setTabContentByPerson(readTab(TAB)!, T)).toBe("applied");
  await settle();
  lastDocSocket().deliver({ type: "removed" });
  await settle();
  notes = [];
}

/// Save here, then whatever its reload left to settle.
async function saveHere(): Promise<Awaited<ReturnType<typeof saveMissingReplicaHere>>> {
  const result = saveMissingReplicaHere(TAB);
  await settle();
  const end = await result;
  await settle();
  return end;
}

/// What a Save here that reloaded nothing leaves of the tab.
function held() {
  const t = readTab(TAB)!;
  return {
    hub: hubFor(TAB),
    pump: pumpFor(TAB),
    allocator: hubFor(TAB)?.replica().clientId,
    text: hubFor(TAB)?.text(),
    saved: t.saved,
    pageMissing: t.fileMissing,
    pumpMissing: replicaReadingOf(t)?.missing,
    unsaved: holdsUnsavedText(t),
    needsCopy: needsCopy(t),
    copies: storedCopies(PATH).filter((c) => c.lock).map((c) => c.text),
    loading: t.loading,
  };
}

type Read = () => Promise<FileResponse>;
const file = (text: string): Read => () => Promise.resolve(answer(PATH, text, { authority_epoch: L2 }));
const noFile: Read = () => Promise.reject(new ApiError(404, "not found"));
const failing: Read = () => Promise.reject(new ApiError(500, "disk full"));

/// The path from here on: the reload's reads answer with `reload`, and a read by any other route with `other`. Counts both.
function path(reload: Read, other: Read = reload): { reads(): number; reloads(): number } {
  const stream = vi.spyOn(api, "readStream").mockImplementation(reload);
  stream.mockClear();
  const read = vi.spyOn(api, "read").mockImplementation(other);
  return { reads: () => stream.mock.calls.length + read.mock.calls.length, reloads: () => stream.mock.calls.length };
}

const taken = () => vi.spyOn(api, "create").mockRejectedValue(new ApiError(409, "exists"));
const lost = () => vi.spyOn(api, "create").mockRejectedValue(new UncertainOutcomeError("POST", "/api/fs", 10_000));
const lands = () => vi.spyOn(api, "create").mockResolvedValue(undefined);

describe("the read of the path after a Save here's create", () => {
  test.each([
    ["refused as taken, where the file holds the tab's text", taken, file(T), { kind: "exists", probe: { found: "verified" } }],
    ["refused as taken, where the file holds other text", taken, file("other\n"), { kind: "exists", probe: { found: "asked" } }],
    ["refused as taken, where no file is there", taken, noFile, { kind: "exists", probe: { found: "absent" } }],
    ["refused as taken, where the read fails", taken, failing, { kind: "exists", probe: { found: "unread", reason: "reading it failed (disk full)" } }],
    ["whose answer was lost, where the file holds the tab's text", lost, file(T), { kind: "uncertain", probe: { found: "verified" } }],
    ["whose answer was lost, where the file holds other text", lost, file("other\n"), { kind: "uncertain", probe: { found: "asked" } }],
    ["whose answer was lost, where no file is there", lost, noFile, { kind: "uncertain", probe: { found: "absent" } }],
    ["whose answer was lost, where the read fails", lost, failing, { kind: "uncertain", probe: { found: "unread", reason: "reading it failed (disk full)" } }],
    ["that landed, where the file holds the tab's text", lands, file(T), { kind: "verified" }],
    ["that landed, where the file holds other text", lands, file("other\n"), { kind: "asked" }],
    ["that landed, where the file is gone again", lands, noFile, { kind: "not-loaded", reason: "the file was gone again when the tab read it" }],
    ["that landed, where the read fails", lands, failing, { kind: "not-loaded", reason: "reading it failed (disk full)" }],
  ] as const)("%s, is one read, the reload's own", async (_what, create, found, outcome) => {
    await gone();
    create();
    const reads = path(found);

    const result = await saveHere();
    await vi.advanceTimersByTimeAsync(5_000);
    await settle();

    expect({ result, reads: reads.reads(), reloads: reads.reloads() }).toEqual({ result: outcome, reads: 1, reloads: 1 });
  });

  test.each([
    ["refused as taken", taken, { kind: "exists", probe: { found: "absent" } }],
    ["whose answer was lost", lost, { kind: "uncertain", probe: { found: "absent" } }],
    ["that landed", lands, { kind: "not-loaded", reason: "the file was gone again when the tab read it" }],
  ] as const)("%s, finding no file where any other read would have found one, says no file is there and leaves the tab missing as it was, with its hub, T and its copy", async (_what, create, outcome) => {
    await gone();
    const before = held();
    expect({ pageMissing: before.pageMissing, pumpMissing: before.pumpMissing, copies: before.copies }).toEqual({ pageMissing: null, pumpMissing: true, copies: [T] });
    create();
    // Only what the reload read is said of the path: a file any other read finds there is never reported beside it.
    path(noFile, file("other\n"));
    const since = docSockets.length;

    const result = await saveHere();
    await vi.advanceTimersByTimeAsync(5_000);
    await settle();
    const after = held();

    expect({
      result,
      sameHub: after.hub === before.hub,
      samePump: after.pump === before.pump,
      text: after.text,
      saved: after.saved === before.saved,
      pageMissing: after.pageMissing,
      pumpMissing: after.pumpMissing,
      unsaved: after.unsaved,
      needsCopy: after.needsCopy,
      copies: after.copies,
      loading: after.loading,
      dialed: docSockets.length - since,
      notes,
    }).toEqual({
      result: outcome,
      sameHub: true,
      samePump: true,
      text: T,
      saved: true,
      pageMissing: null,
      pumpMissing: true,
      unsaved: true,
      needsCopy: true,
      copies: [T],
      loading: false,
      dialed: 0,
      notes: [],
    });
  });

  test.each([
    ["refused as taken", taken, { kind: "exists", probe: { found: "unread", reason: "reading it failed (disk full)" } }],
    ["whose answer was lost", lost, { kind: "uncertain", probe: { found: "unread", reason: "reading it failed (disk full)" } }],
    ["that landed", lands, { kind: "not-loaded", reason: "reading it failed (disk full)" }],
  ] as const)("%s, failing where any other read would have found a file, names the failure in the outcome alone and leaves the tab as it was", async (_what, create, outcome) => {
    await gone();
    const before = held();
    create();
    path(failing, file(T));

    const result = await saveHere();
    const after = held();

    expect({ result, notes, sameHub: after.hub === before.hub, text: after.text, pageMissing: after.pageMissing, pumpMissing: after.pumpMissing, copies: after.copies, error: readTab(TAB)!.error })
      .toEqual({ result: outcome, notes: [], sameHub: true, text: T, pageMissing: null, pumpMissing: true, copies: [T], error: null });
  });

  test.each([
    ["finds no file", noFile, { kind: "exists", probe: { found: "absent" } }],
    ["fails", failing, { kind: "exists", probe: { found: "unread", reason: "reading it failed (disk full)" } }],
  ] as const)("refused as taken, with a save asked for while it read, which then %s: the save's word that the file is still loading is gone once the read ends", async (_what, found, outcome) => {
    await gone();
    taken();
    let answerRead = (): void => {};
    const waits: Read = () => new Promise((resolve, reject) => (answerRead = () => void found().then(resolve, reject)));
    // Any other read of the path would have found a file at once.
    path(waits, file(T));

    const saving = saveMissingReplicaHere(TAB);
    await settle();
    await saveTab(readTab(TAB)!);
    const during = readTab(TAB)!.error;
    answerRead();
    const result = await saving;

    expect({ result, during, after: readTab(TAB)!.error, text: hubFor(TAB)?.text() }).toEqual({ result: outcome, during: "file is still loading", after: null, text: T });
  });

  test.each([
    ["refused as taken", taken, { kind: "exists", probe: { found: "unread", reason: "the tab changed meanwhile" } }],
    ["whose answer was lost", lost, { kind: "uncertain", probe: { found: "unread", reason: "the tab changed meanwhile" } }],
  ] as const)("%s, finding no file only after the tab was renamed away and back, says nothing of the file now at the path", async (_what, create, outcome) => {
    await gone();
    create();
    let answerRead = (): void => {};
    const waits: Read = () => new Promise((_resolve, reject) => (answerRead = () => reject(new ApiError(404, "not found"))));
    path(waits);
    vi.spyOn(api, "search").mockResolvedValue([]);

    const saving = saveMissingReplicaHere(TAB);
    await settle();
    // The page hears elsewhere that the file is gone, which ends the tab's loading state with the read still out; the renames then end no load.
    markTabFileMissing(TAB);
    rekeyTabsForRename(PATH, "notes/b.md");
    rekeyTabsForRename("notes/b.md", PATH);
    await settle();
    answerRead();
    const result = await saving;
    await settle();

    expect({ result, text: hubFor(TAB)?.text(), copies: storedCopies(PATH).filter((c) => c.lock).map((c) => c.text) }).toEqual({ result: outcome, text: T, copies: [T] });
  });

  const MOVED_ON = "the tab changed meanwhile";

  test.each([
    ["refused as taken, finding the tab's text there", taken, file(T), { kind: "exists", probe: { found: "unread", reason: MOVED_ON } }],
    ["refused as taken, finding other text there", taken, file("other\n"), { kind: "exists", probe: { found: "unread", reason: MOVED_ON } }],
    ["refused as taken, failing", taken, failing, { kind: "exists", probe: { found: "unread", reason: MOVED_ON } }],
    ["whose answer was lost, finding the tab's text there", lost, file(T), { kind: "uncertain", probe: { found: "unread", reason: MOVED_ON } }],
    ["whose answer was lost, finding other text there", lost, file("other\n"), { kind: "uncertain", probe: { found: "unread", reason: MOVED_ON } }],
    ["whose answer was lost, failing", lost, failing, { kind: "uncertain", probe: { found: "unread", reason: MOVED_ON } }],
    ["that landed, finding the tab's text there", lands, file(T), { kind: "not-loaded", reason: MOVED_ON }],
    ["that landed, finding other text there", lands, file("other\n"), { kind: "not-loaded", reason: MOVED_ON }],
    ["that landed, failing", lands, failing, { kind: "not-loaded", reason: MOVED_ON }],
  ] as const)("%s only after the tab was renamed away and back, reloads nothing, says nothing of the file now at the path and leaves the tab as the renames left it", async (_what, create, found, outcome) => {
    await gone();
    create();
    let answerRead = (): void => {};
    const waits: Read = () => new Promise((resolve, reject) => (answerRead = () => void found().then(resolve, reject)));
    const reads = path(waits);
    vi.spyOn(api, "search").mockResolvedValue([]);

    const saving = saveMissingReplicaHere(TAB);
    await settle();
    // The page hears elsewhere that the file is gone, which ends the tab's loading state with the read still out; the renames then end no load.
    markTabFileMissing(TAB);
    rekeyTabsForRename(PATH, "notes/b.md");
    rekeyTabsForRename("notes/b.md", PATH);
    await settle();
    const before = held();
    const since = docSockets.length;
    notes = [];
    answerRead();
    const result = await saving;
    await settle();
    await vi.advanceTimersByTimeAsync(5_000);
    await settle();
    const after = held();

    expect({
      result,
      reads: reads.reads(),
      sameHub: after.hub === before.hub,
      samePump: after.pump === before.pump,
      sameAllocator: after.allocator === before.allocator,
      text: after.text,
      saved: after.saved === before.saved,
      pageMissing: after.pageMissing,
      pumpMissing: after.pumpMissing,
      unsaved: after.unsaved,
      needsCopy: after.needsCopy,
      copies: after.copies,
      loading: after.loading,
      error: readTab(TAB)!.error,
      dialed: docSockets.length - since,
      notes,
    }).toEqual({
      result: outcome,
      reads: 1,
      sameHub: true,
      samePump: true,
      sameAllocator: true,
      text: T,
      saved: true,
      // The page's word that the file is gone, heard before the renames, with no place suggested for it.
      pageMissing: { path: PATH, fragment: null, suggestedPath: null },
      pumpMissing: true,
      unsaved: true,
      needsCopy: true,
      copies: [T],
      loading: false,
      error: null,
      dialed: 0,
      notes: [],
    });
  });

  test("refused as taken, finding no file only after the tab's hub was retired, says nothing of the file at the path", async () => {
    await gone();
    taken();
    let answerRead = (): void => {};
    const waits: Read = () => new Promise((_resolve, reject) => (answerRead = () => reject(new ApiError(404, "not found"))));
    path(waits);

    const saving = saveMissingReplicaHere(TAB);
    await settle();
    retireTabDoc(TAB);
    answerRead();
    const result = await saving;
    await settle();

    expect(result).toEqual({ kind: "exists", probe: { found: "unread", reason: MOVED_ON } });
  });
});
