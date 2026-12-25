// @vitest-environment jsdom
//
// Save here at a path a move this page asked for is taking away. chan-server renames the file and has the session at the path it left say the file is gone before it answers the move, so until the page has followed that answer the tab is still at the path the file left, and a create there would put a second file where the first one was. A pumped tab's Save here is refused then, as it is asked and again as its create is handed to fetch, with nothing proved spent, sent or changed, and its pump stays stopped with its text kept; a classic tab's reads nothing as it is asked and creates nothing where the move began while it read. Once the move has ended with the tab still at the path, Save here writes there as before. Through the real tab, registry and sync modules in a page with Web Locks.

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
import { installRecovery, storedCopies } from "../__tests__/recoveryStorage";
import { blank, goLive, installDocSockets, lastDocSocket, load, proveGone, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setFetchImpl, setGatewayCsrfTokenReader, setSocketFactory } from "../api/transport";
import type { FileResponse, FileWriteResponse } from "../api/types";
import { setNotifyHandler } from "./notify.svelte";
import { pumpFor, replicaReadingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  forgetFileChecksForTests,
  ownMoveIsOut,
  saveMissingReplicaHere,
  saveMissingTabHere,
  setTabContentByPerson,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "leaving-tab";
const FOLDER = "notes/sub";
const A = "notes/sub/a.md";
const T = "hello!\n";
const MOVING = "Not saved: a move of this file is still under way. Nothing was written.";

/// The moves this page has out in a test, ended at its end.
let out: string[][];
/// The reads of a whole file the page asks for outside a load (a classic Save here's, a move's end asking about a tab it left), each answered by hand.
let reads: { path: string; answer(found: FileResponse): void; fail(reason: unknown): void }[];
let notes: string[];
let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  workspace.info = { root: "/w", label: "w" } as never;
  out = [];
  reads = [];
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
  stop = installRecovery();
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "read").mockImplementation((path) => new Promise((resolve, reject) => {
    reads.push({ path, answer: resolve, fail: reject });
  }));
});

afterEach(async () => {
  for (const sources of out) ownMoveIsOut(sources, false);
  forgetFileChecksForTests();
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
  setFetchImpl(null);
  setGatewayCsrfTokenReader(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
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

/// A move this page asked for of `sources` is on its way.
function moveOut(sources: string[]): void {
  out.push(sources);
  ownMoveIsOut(sources, true);
}

/// That move has ended: refused, failed, or answered with the tab left where it was.
function moveEnded(sources: string[]): void {
  out = out.filter((s) => s !== sources);
  ownMoveIsOut(sources, false);
}

/// The two shapes of a move that takes the tab's path away: of its file, and of a folder above it.
const SOURCES = [["its file", [A]], ["the folder above it", [FOLDER]]] as const;

describe("a pumped tab whose pump heard the file go, at a path this page's own move is taking away", () => {
  /// The tab live over "hello\n" and edited to T, the push unanswered.
  async function pumped(): Promise<void> {
    resetLayout([blank(TAB, A)]);
    await load(TAB, "hello\n");
    await settle();
    goLive();
    await settle();
    expect(setTabContentByPerson(readTab(TAB)!, T)).toBe("applied");
    await settle();
  }

  /// The server's session at the path says the file is gone.
  async function removed(): Promise<void> {
    lastDocSocket().deliver({ type: "removed" });
    await settle();
  }

  /// What must stay through a refused Save here: the pump stopped over a file that is gone, the tab's text, and its copy on this device.
  function kept() {
    const t = readTab(TAB)!;
    return {
      pump: pumpFor(TAB) !== undefined,
      pumpMissing: replicaReadingOf(t)?.missing,
      pageMissing: t.fileMissing,
      content: t.content,
      copies: storedCopies(A).filter((c) => c.lock).map((c) => c.text),
    };
  }
  const KEPT = { pump: true, pumpMissing: true, pageMissing: null, content: T, copies: [T] };
  /// While the move is out the pump's check of the file waits for its end: nothing says the file is gone yet, and the text and its copy are kept.
  const WAITING = { ...KEPT, pumpMissing: false };

  /// The server says the file is gone and the pump's check proves it.
  async function gone(): Promise<void> {
    await proveGone(TAB, () => lastDocSocket().deliver({ type: "removed" }), settle);
    await settle();
  }

  test.each(SOURCES)("a move of %s: Save here creates nothing and says the move is under way, and the pump's check waits while the move is out, with its text and copy kept", async (_what, sources) => {
    await pumped();
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    const stream = vi.spyOn(api, "readStream").mockImplementation(() => new Promise(() => {}));
    const loads = stream.mock.calls.length;
    moveOut([...sources]);
    await removed();
    const before = kept();

    const saving = saveMissingReplicaHere(TAB);
    await settle();

    expect({ creates: create.mock.calls, loads: stream.mock.calls.length - loads }).toEqual({ creates: [], loads: 0 });
    expect({ before, result: await saving, after: kept() }).toEqual({ before: WAITING, result: { kind: "refused", why: "moving" }, after: WAITING });
  });

  test("a move that began while its create waited on the desktop's token: the create is not sent, and it says the move is under way", async () => {
    await pumped();
    await gone();
    let granted: (token: string) => void = () => {};
    setGatewayCsrfTokenReader(() => new Promise<string>((resolve) => (granted = resolve)));
    const sent: string[] = [];
    setFetchImpl(async (_url, init) => {
      if (init?.method === "POST") sent.push((JSON.parse(String(init.body)) as { content: string }).content);
      return new Response("", { status: 201 });
    });
    vi.spyOn(api, "readStream").mockImplementation(() => new Promise(() => {}));

    const saving = saveMissingReplicaHere(TAB);
    await settle();
    const before = [...sent];
    moveOut([FOLDER]);
    granted("t1");
    await settle();

    expect({ before, sent }).toEqual({ before: [], sent: [] });
    expect({ result: await saving, after: kept() }).toEqual({ result: { kind: "refused", why: "moving" }, after: KEPT });
  });

  test.each(SOURCES)("a move of %s that ended with the tab still at its path: Save here creates the file there (control)", async (_what, sources) => {
    await pumped();
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    vi.spyOn(api, "readStream").mockImplementation(() => new Promise(() => {}));
    const moving = [...sources];
    moveOut(moving);
    await removed();
    await proveGone(TAB, () => moveEnded(moving), settle);

    void saveMissingReplicaHere(TAB);
    await settle();

    expect(create.mock.calls).toEqual([[A, false, T]]);
  });
});

describe("a classic tab missing its file, at a path this page's own move is taking away", () => {
  let writes: { path: string; content: string; createOnly: boolean }[];

  beforeEach(() => {
    writes = [];
    vi.spyOn(api, "write").mockImplementation(async (path, content, ...rest) => {
      writes.push({ path, content, createOnly: rest[5] === true });
      return { path, mtime: 9, mtime_ns: "9000" } as FileWriteResponse;
    });
    resetLayout([fileTab({ id: TAB, path: A, content: T, saved: "hello\n", savedMtime: 7, mode: "source", fileMissing: { path: A, fragment: null } })]);
  });

  function held() {
    const t = readTab(TAB)!;
    return { missing: t.fileMissing?.path ?? null, savedMtime: t.savedMtime ?? null, createOnly: t.createOnly === true, content: t.content };
  }
  const HELD = { missing: A, savedMtime: 7, createOnly: false, content: T };

  test("a move of the folder above it: Save here reads and writes nothing, and says the move is under way", async () => {
    moveOut([FOLDER]);

    const saving = saveMissingTabHere(TAB);
    await turns();

    expect({ reads: reads.map((r) => r.path), writes, notes, tab: held() }).toEqual({ reads: [], writes: [], notes: [MOVING], tab: HELD });
    await saving;
  });

  test("a move of the folder above it that began while Save here read the path, the read finding no file: nothing is created, and the tab keeps its file time", async () => {
    const saving = saveMissingTabHere(TAB);
    await turns();
    const asked = reads.map((r) => r.path);
    moveOut([FOLDER]);

    reads[0]!.fail(new ApiError(404, "not found"));
    await saving;
    await turns();

    expect({ asked, writes, notes, tab: held() }).toEqual({ asked: [A], writes: [], notes: [MOVING], tab: HELD });
  });

  test("a move that ended with the tab still at its path: Save here creates the file there (control)", async () => {
    const moving = [FOLDER];
    moveOut(moving);
    moveEnded(moving);

    const saving = saveMissingTabHere(TAB);
    await turns();
    reads[0]!.fail(new ApiError(404, "not found"));
    await saving;
    await turns();

    expect({ writes, notes, missing: readTab(TAB)!.fileMissing }).toEqual({ writes: [{ path: A, content: T, createOnly: true }], notes: [], missing: null });
  });
});
