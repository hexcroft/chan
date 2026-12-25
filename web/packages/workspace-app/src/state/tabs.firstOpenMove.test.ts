// @vitest-environment jsdom
//
// A first open's tab holds no buffer of its own until its read installs one. A word that its file is gone (the workspace's root went missing, say) stops the tab reading as loading and ends no read. A move the tab then follows leaves that read at the path the file left, where its answer installs nothing, so the move reads the file again where it now is, as it does for a first open still loading: the tab never stands as an empty editor for a file nothing read. Through the real tab module, with every read answered by hand.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads: the pumped tab below needs one.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

import "./docSyncReplica.svelte";
import { L2 } from "../__tests__/replicaPump";
import { answer, blank, docSockets, goLive, installDocSockets, lastDocSocket, proveGone, turns } from "../__tests__/replicaSync";
import { storedCopies } from "../__tests__/recoveryStorage";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import { closeBarrierOp, lowerCloseBarrier, raiseCloseBarrier } from "./closeBarrier.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { installRecoveryCopies, needsCopy } from "./recoveryCopies.svelte";
import { hubFor, pumpFor, replicaReadingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  attemptInPlaceReopen,
  clearMovedTabMissing,
  clearRecentlyClosedTabsForTest,
  holdsUnsavedText,
  markTabFileMissing,
  openFileTabs,
  openInPane,
  refreshTabFromDisk,
  rekeyTabsForRename,
  reloadTabFromDisk,
  saveMissingReplicaHere,
  setTabContentByPerson,
  type FileTab,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

const PANE = "pane-test";
const A = "notes/a.md";
const B = "notes/b.md";
const OP = "close-op";

/// The reads of whole files the page asks for, each answered by hand.
type Read = {
  path: string;
  signal: AbortSignal | undefined;
  answer(content: string, extra?: Partial<FileResponse>): void;
  fail(reason: unknown): void;
};
let reads: Read[];
let notes: string[];

beforeEach(() => {
  localStorage.clear();
  // The tabs here are classic, in a page opted out of live sync, but for the pumped one at the end.
  localStorage.setItem("chan.docsync", "0");
  workspace.info = { root: "/w", label: "w" } as never;
  reads = [];
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  vi.spyOn(api, "search").mockResolvedValue([]);
  park();
  resetLayout([]);
});

/// From here on every read waits in `reads` for its answer.
function park(): void {
  reads = [];
  vi.spyOn(api, "readStream").mockImplementation((path, opts) => new Promise((resolve, reject) => {
    reads.push({ path, signal: opts?.signal, answer: (content, extra = {}) => resolve(answer(path, content, extra)), fail: reject });
  }));
}

afterEach(async () => {
  const op = closeBarrierOp();
  if (op !== null) lowerCloseBarrier(op);
  setNotifyHandler(() => {});
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
});

/// Opens A in a new tab, its read parked.
async function open(): Promise<{ id: string; opening: Promise<void> }> {
  const opening = openInPane(PANE, A, { mode: "source" });
  await turns(40);
  return { id: openFileTabs()[0]!.id, opening };
}

/// What the file browser does at the answer of a move of the tab's file.
async function moved(id: string, from: string, to: string): Promise<void> {
  rekeyTabsForRename(from, to);
  clearMovedTabMissing(id);
  await turns(40);
}

/// The old read's answer: the file's text before the move, no file, or a failure.
function answerOld(read: Read, code: number): void {
  if (code === 200) read.answer("text before the move\n");
  else read.fail(new ApiError(code, code === 404 ? "not found" : "late failure"));
}

const asked = () => reads.map((r) => r.path);

/// The read a move started for the tab, at the path the tab is now at: never the first open's own.
function freshRead(id: string): Read {
  const read = reads.at(-1)!;
  expect({ reads: reads.length > 1, path: read.path }).toEqual({ reads: true, path: readTab(id)!.path });
  return read;
}

function shown(id: string) {
  const t = readTab(id)!;
  return { path: t.path, text: t.content, saved: t.saved, loading: t.loading, missing: t.fileMissing?.path ?? null, error: t.error };
}

const ONE = [[A, B]] as const;
const BACK = [[A, B], [B, A]] as const;
const TRIPS = [["one move", ONE], ["a move away and back", BACK]] as const;
const OLD = [200, 404, 500] as const;
const CASES = TRIPS.flatMap(([name, trip]) => OLD.map((old) => [name, old, trip] as const));
const FRESH = "the file's text\n";

describe("a first open told its file is gone while its read is out, then moved", () => {
  test.each(CASES)("%s, the old read answering %i: the file is read where it now is, and the old answer installs nothing", async (_name, old, trip) => {
    const { id, opening } = await open();
    markTabFileMissing(id);
    expect(shown(id)).toMatchObject({ loading: false, missing: A });
    for (const [from, to] of trip) await moved(id, from, to);
    const at = trip.at(-1)![1];
    const reading = { path: at, text: "", saved: "", loading: true, missing: null, error: null };

    expect({ asked: asked(), tab: shown(id) }).toEqual({ asked: [A, ...trip.map((move) => move[1])], tab: reading });
    answerOld(reads[0]!, old);
    await opening;
    await turns(40);
    expect(shown(id)).toEqual(reading);
    freshRead(id).answer(FRESH);
    await turns(40);
    expect({ tab: shown(id), empty: readTab(id)!.openedEmpty, notes }).toEqual({
      tab: { path: at, text: FRESH, saved: FRESH, loading: false, missing: null, error: null },
      empty: false,
      notes: [],
    });
  });

  test.each(OLD)("the old read answering %i after the fresh text is in changes nothing", async (old) => {
    const { id, opening } = await open();
    markTabFileMissing(id);
    await moved(id, A, B);
    freshRead(id).answer(FRESH);
    await turns(40);
    answerOld(reads[0]!, old);
    await opening;
    await turns(40);

    expect({ asked: asked(), tab: shown(id), notes }).toEqual({
      asked: [A, B],
      tab: { path: B, text: FRESH, saved: FRESH, loading: false, missing: null, error: null },
      notes: [],
    });
  });

  test("a rename followed once the missing state has ended reads the file again too", async () => {
    const { id } = await open();
    markTabFileMissing(id);
    readTab(id)!.fileMissing = null;
    rekeyTabsForRename(A, B);
    await turns(40);
    freshRead(id).answer(FRESH);
    await turns(40);

    expect({ asked: asked(), tab: shown(id) }).toEqual({
      asked: [A, B],
      tab: { path: B, text: FRESH, saved: FRESH, loading: false, missing: null, error: null },
    });
  });

  test.each(TRIPS)("%s, then a fresh read that fails: the tab shows the failure, never an empty editor", async (_name, trip) => {
    const { id } = await open();
    markTabFileMissing(id);
    for (const [from, to] of trip) await moved(id, from, to);
    freshRead(id).fail(new ApiError(500, "disk full"));
    await turns(40);

    expect({ asked: asked().length, tab: shown(id), notes }).toEqual({
      asked: trip.length + 1,
      tab: { path: trip.at(-1)![1], text: "", saved: "", loading: false, missing: null, error: "disk full" },
      notes: [],
    });
  });

  test.each(TRIPS)("%s, then a fresh read that finds no file: the tab is missing the file at its own path", async (_name, trip) => {
    const { id } = await open();
    markTabFileMissing(id);
    for (const [from, to] of trip) await moved(id, from, to);
    freshRead(id).fail(new ApiError(404, "not found"));
    await turns(40);
    const at = trip.at(-1)![1];

    expect({ asked: asked().length, tab: shown(id) }).toEqual({
      asked: trip.length + 1,
      tab: { path: at, text: "", saved: "", loading: false, missing: at, error: null },
    });
  });

  test("under a close that froze the tab, the fresh read still installs, as a first open's does", async () => {
    const { id } = await open();
    markTabFileMissing(id);
    raiseCloseBarrier(OP, { kind: "targets", lifetimes: new Set([readTab(id)!.tabLifetimeId]), panes: new Set() });
    await moved(id, A, B);
    freshRead(id).answer(FRESH);
    await turns(40);

    expect({ asked: asked(), tab: shown(id) }).toEqual({
      asked: [A, B],
      tab: { path: B, text: FRESH, saved: FRESH, loading: false, missing: null, error: null },
    });
  });

  test("a first open that found no file, re-opened in place and moved while that read is out: a fresh read that fails shows the failure", async () => {
    const { id, opening } = await open();
    reads[0]!.fail(new ApiError(404, "not found"));
    await opening;
    expect(shown(id)).toMatchObject({ loading: false, missing: A });
    void attemptInPlaceReopen(id);
    await turns(40);
    expect({ asked: asked(), loading: readTab(id)!.loading }).toEqual({ asked: [A, A], loading: true });
    await moved(id, A, B);
    expect(asked()).toEqual([A, A, B]);
    reads[2]!.fail(new ApiError(500, "disk full"));
    await turns(40);

    expect({ asked: asked(), tab: shown(id) }).toEqual({
      asked: [A, A, B],
      tab: { path: B, text: "", saved: "", loading: false, missing: null, error: "disk full" },
    });
  });
});

describe("a first open that found no file and reads nothing now", () => {
  test("moved with a file that came to its path, it stays missing: no empty editor stands for the file", async () => {
    const { id, opening } = await open();
    reads[0]!.fail(new ApiError(404, "not found"));
    await opening;
    await moved(id, A, B);

    expect({ asked: asked(), tab: shown(id) }).toEqual({
      asked: [A],
      tab: { path: B, text: "", saved: "", loading: false, missing: A, error: null },
    });
  });

  test("at the path a move brings a file to, it stays missing", async () => {
    const { id, opening } = await open();
    reads[0]!.fail(new ApiError(404, "not found"));
    await opening;
    // The file browser's move of another file to A: no tab is at the path it left, and the tab at A hears the answer.
    rekeyTabsForRename("notes/elsewhere.md", A);
    clearMovedTabMissing(id);
    await turns(40);

    expect({ asked: asked(), tab: shown(id) }).toEqual({
      asked: [A],
      tab: { path: A, text: "", saved: "", loading: false, missing: A, error: null },
    });
  });
});

describe("what a move leaves as it was", () => {
  test.each(TRIPS)("a first open still loading takes its replacement read: %s", async (_name, trip) => {
    const { id, opening } = await open();
    for (const [from, to] of trip) await moved(id, from, to);
    answerOld(reads[0]!, 200);
    await opening;
    await turns(40);
    freshRead(id).answer(FRESH);
    await turns(40);
    const at = trip.at(-1)![1];

    expect({ asked: asked(), tab: shown(id), notes }).toEqual({
      asked: [A, ...trip.map((move) => move[1])],
      tab: { path: at, text: FRESH, saved: FRESH, loading: false, missing: null, error: null },
      notes: [],
    });
  });

  test("a first open still loading under a close that froze the tab installs its replacement read", async () => {
    const { id } = await open();
    raiseCloseBarrier(OP, { kind: "targets", lifetimes: new Set([readTab(id)!.tabLifetimeId]), panes: new Set() });
    await moved(id, A, B);
    freshRead(id).answer(FRESH);
    await turns(40);

    expect({ asked: asked(), tab: shown(id) }).toEqual({
      asked: [A, B],
      tab: { path: B, text: FRESH, saved: FRESH, loading: false, missing: null, error: null },
    });
  });

  test.each([[404, { missing: A, error: null }], [500, { missing: null, error: "disk full" }]] as const)(
    "a first open whose read ended with %i is not read again by a rename of its folder",
    async (code, left) => {
      const { id, opening } = await open();
      reads[0]!.fail(new ApiError(code, code === 404 ? "not found" : "disk full"));
      await opening;
      rekeyTabsForRename("notes", "archive");
      await turns(40);

      expect({ asked: asked(), tab: shown(id) }).toEqual({
        asked: [A],
        tab: { path: "archive/a.md", text: "", saved: "", loading: false, ...left },
      });
    },
  );

  // Each is one part of a buffer of the tab's own, written while the first read is out: a tab that holds any of them is left to the read's own end.
  const PARTS: Array<[string, Partial<FileTab>]> = [
    ["text", { content: "typed" }],
    ["a saved text", { saved: "was here" }],
    ["a file time", { savedMtime: 7 }],
    ["a file time in nanoseconds", { savedMtimeNs: "7000" }],
    ["a session's version", { authorityVersion: 3 }],
    ["the unsaved mark", { unresolvedLiveSave: true }],
    ["an empty file's text", { openedEmpty: true }],
  ];
  test.each(PARTS)("a tab that holds %s keeps it: nothing is read over it and no load is ended", async (_name, part) => {
    const { id, opening } = await open();
    markTabFileMissing(id);
    Object.assign(readTab(id)!, part);
    for (const [from, to] of BACK) await moved(id, from, to);
    const during = { asked: asked(), aborted: reads[0]!.signal?.aborted, notes: [...notes], loading: readTab(id)!.loading };
    answerOld(reads[0]!, 200);
    await opening;
    await turns(40);

    expect({ during, asked: asked(), tab: readTab(id) }).toMatchObject({
      during: { asked: [A], aborted: false, notes: [], loading: false },
      asked: [A],
      tab: { path: A, content: "", saved: "", error: null, ...part },
    });
  });

  test.each(OLD)("a tab with edits keeps its text, saved text and token across a move away and back, its reload answering %i", async (old) => {
    resetLayout([fileTab({ id: "doc", path: A, content: "edited", saved: "kept", savedMtime: 7, mode: "source" })]);
    const reloading = reloadTabFromDisk("doc");
    await turns(40);
    expect(readTab("doc")!.loading).toBe(true);
    markTabFileMissing("doc");
    for (const [from, to] of BACK) await moved("doc", from, to);
    answerOld(reads[0]!, old);
    await reloading;
    await turns(40);

    expect({ asked: asked(), tab: readTab("doc"), unsaved: holdsUnsavedText(readTab("doc")!), notes }).toMatchObject({
      asked: [A],
      tab: { path: A, content: "edited", saved: "kept", savedMtime: 7, loading: false, fileMissing: null, error: null },
      unsaved: true,
      notes: [],
    });
  });

  test.each(OLD)("a tab that read an empty file keeps it and its tokens across a move away and back, its refresh answering %i", async (old) => {
    const { id, opening } = await open();
    reads[0]!.answer("");
    await opening;
    const installed = { content: "", saved: "", savedMtime: 2, savedMtimeNs: "2000", authorityVersion: 1, openedEmpty: true };
    expect(readTab(id)).toMatchObject(installed);
    const refreshing = refreshTabFromDisk(id);
    await turns(40);
    expect(readTab(id)!.loading).toBe(true);
    markTabFileMissing(id);
    for (const [from, to] of BACK) await moved(id, from, to);
    answerOld(reads[1]!, old);
    expect(await refreshing).toBe("ended");
    await turns(40);

    expect({ asked: asked(), tab: readTab(id), notes }).toMatchObject({
      asked: [A, A],
      tab: { path: A, ...installed, loading: false, fileMissing: null, error: null },
      notes: [],
    });
  });

  test("a missing tab's text is kept where the rename's reload finds the file back with other text", async () => {
    resetLayout([fileTab({ id: "doc", path: A, content: "kept", saved: "kept", savedMtime: 7, mode: "source", fileMissing: { path: A, fragment: null } })]);
    void refreshTabFromDisk("doc");
    await turns(40);
    expect(readTab("doc")!.loading).toBe(true);
    rekeyTabsForRename("notes", "archive");
    await turns(40);
    reads.at(-1)!.answer("other text");
    await turns(40);

    expect({ asked: asked(), tab: readTab("doc"), unsaved: holdsUnsavedText(readTab("doc")!), notes }).toMatchObject({
      asked: [A, "archive/a.md"],
      tab: { path: "archive/a.md", content: "kept", saved: "kept", savedMtime: 7, loading: false },
      unsaved: true,
      notes: ["archive/a.md is back with other text. The tab keeps its text, unsaved."],
    });
  });
});

describe("a missing tab a pump holds, moved while its Save here reads the path", () => {
  const TAB = "pumped-tab";
  const T = "hello!\n";
  let stop: () => void = () => {};

  beforeEach(() => {
    vi.useFakeTimers();
    localStorage.removeItem("chan.docsync");
    installDocSockets();
    stop = installRecoveryCopies();
    resetLayout([blank(TAB)]);
  });

  afterEach(() => {
    stop();
    resetTabDocsForTests();
    setSocketFactory(null);
    vi.useRealTimers();
  });

  async function settle(): Promise<void> {
    await turns();
    await settleLocks(10);
    flushSync();
    await turns();
  }

  /// What the tab holds: its hub, pump and allocator, its text and saved text, both missing states, and its copy.
  function held() {
    const t = readTab(TAB)!;
    return {
      hub: hubFor(TAB),
      pump: pumpFor(TAB),
      allocator: hubFor(TAB)?.replica().clientId,
      text: hubFor(TAB)?.text(),
      content: t.content,
      saved: t.saved,
      pageMissing: t.fileMissing,
      pumpMissing: replicaReadingOf(t)?.missing,
      unsaved: holdsUnsavedText(t),
      needsCopy: needsCopy(t),
      copies: storedCopies(A).filter((c) => c.lock).map((c) => c.text),
      loading: t.loading,
      error: t.error,
    };
  }

  test.each(OLD)("it keeps its hub, pump, text, missing state and copy, the read answering %i", async (old) => {
    // Live over "hello\n", edited to T with the push unanswered, then told by its pump that its file is gone.
    vi.spyOn(api, "readStream").mockResolvedValue(answer(A, "hello\n"));
    await reloadTabFromDisk(TAB);
    await settle();
    goLive();
    await settle();
    expect(setTabContentByPerson(readTab(TAB)!, T)).toBe("applied");
    await settle();
    await proveGone(TAB, () => lastDocSocket().deliver({ type: "removed" }), settle);
    await settle();
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    park();

    const saving = saveMissingReplicaHere(TAB);
    await settle();
    // The page hears elsewhere that the file is gone, which stops the tab reading as loading with the read still out.
    markTabFileMissing(TAB);
    const marked = held();
    for (const [from, to] of BACK) {
      rekeyTabsForRename(from, to);
      await settle();
    }
    const before = held();
    const sockets = docSockets.length;
    notes = [];
    if (old === 200) reads[0]!.answer("text before the move\n", { authority_epoch: L2 });
    else answerOld(reads[0]!, old);
    const result = await saving;
    await settle();
    const after = held();

    expect({ result, asked: asked(), aborted: reads[0]!.signal?.aborted, notes, sockets: docSockets.length - sockets }).toEqual({
      result: { kind: "not-loaded", reason: "the tab changed meanwhile" },
      asked: [A],
      aborted: false,
      notes: [],
      sockets: 0,
    });
    expect(before).toEqual(marked);
    expect(after).toEqual(before);
    expect(after).toMatchObject({ text: T, content: T, pageMissing: { path: A }, pumpMissing: true, unsaved: true, needsCopy: true, copies: [T], loading: false });
    expect(after.hub).toBe(marked.hub);
    expect(after.pump).toBe(marked.pump);
  });
});
