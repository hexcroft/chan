// @vitest-environment jsdom
//
// A classic tab's Save here reads its path before it writes, and that read takes a round trip or more. Its answer is taken only by the tab the read was made for: of the same life at the same path, with no load begun since, no rename followed since, no pump bound since and the same missing state. A tab that reloaded into a pump and was then told again that its file is gone is another writer's tab missing another file: the old read's answer, the file's text and its absence alike, ends no missing state of it, asks its pump for no Save, opens no write conflict, changes none of its tokens and creates nothing. Through the real tab, registry and sync modules, with every read of a whole file answered by hand.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { answer, blank, goLive, installDocSockets, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import type { FileResponse, FileWriteResponse } from "../api/types";
import { setNotifyHandler } from "./notify.svelte";
import { pumpFor, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  clearMovedTabMissing,
  clearRecentlyClosedTabsForTest,
  conflictDialog,
  dismissConflict,
  forgetFileChecksForTests,
  markTabFileMissing,
  rekeyTabsForRename,
  saveMissingTabHere,
  scheduleMissingFileCheck,
  setTabContentByPerson,
} from "./tabs.svelte";

const TAB = "classic-tab";
const ELSEWHERE = "notes/b.md";
const DISK = "hello\n";
const TYPED = "hello!\n";

/// The reads of a whole file the page asks for outside a load (a Save here's, a check's), each answered by hand.
type Read = { path: string; answer(found: FileResponse): void; fail(reason: unknown): void };
let reads: Read[];
/// Every write the page sent: its path, its text and whether it creates only.
let writes: { path: string; content: string; createOnly: boolean }[];
let creates: number;

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  reads = [];
  writes = [];
  creates = 0;
  setNotifyHandler(() => {});
  installDocSockets();
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "read").mockImplementation((path) => new Promise((resolve, reject) => {
    reads.push({ path, answer: resolve, fail: reject });
  }));
  vi.spyOn(api, "write").mockImplementation(async (path, content, ...rest) => {
    writes.push({ path, content, createOnly: rest[5] === true });
    return { path, mtime: 9, mtime_ns: "9000" } as FileWriteResponse;
  });
  vi.spyOn(api, "create").mockImplementation(async () => {
    creates += 1;
  });
});

afterEach(async () => {
  dismissConflict();
  forgetFileChecksForTests();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

const gone = (): ApiError => new ApiError(404, "not found");

/// A classic tab over DISK, its page opted out of live sync as it loaded, then told that its file is gone. `typed`: it holds TYPED, unsaved.
async function classicMissing(typed = false): Promise<void> {
  localStorage.setItem("chan.docsync", "0");
  resetLayout([blank(TAB)]);
  await load(TAB, DISK);
  await turns();
  if (typed) expect(setTabContentByPerson(readTab(TAB)!, TYPED)).toBe("applied");
  markTabFileMissing(TAB);
  await turns();
  expect({ pumped: pumpFor(TAB) !== undefined, missing: readTab(TAB)!.fileMissing !== null }).toEqual({ pumped: false, missing: true });
}

/// The tab's Save here goes out and its read of the path waits in `reads`. The Save here's end comes wrapped, so that awaiting this does not wait for it.
async function saveHere(): Promise<{ saving: Promise<void> }> {
  const saving = saveMissingTabHere(TAB);
  await turns();
  expect(reads.map((r) => r.path)).toEqual([PATH]);
  return { saving };
}

/// The page opts back into live sync and the tab reloads the file, which holds the tab's text, into a pump; the page is then told again that the file is gone.
async function reloadedPumpedThenMissing(extra: Partial<FileResponse> = {}): Promise<void> {
  localStorage.removeItem("chan.docsync");
  await load(TAB, DISK, extra);
  await turns();
  goLive();
  await turns();
  expect({ pumped: pumpFor(TAB) !== undefined, missing: readTab(TAB)!.fileMissing }).toEqual({ pumped: true, missing: null });
  markTabFileMissing(TAB);
  await turns();
}

/// What the old read's answer must leave as it was: the tab's writer, its missing state, its tokens and its create-only mark.
function held() {
  const t = readTab(TAB)!;
  return {
    pumped: pumpFor(TAB) !== undefined,
    missing: t.fileMissing === null ? null : t.fileMissing.path,
    savedMtime: t.savedMtime ?? null,
    savedMtimeNs: t.savedMtimeNs ?? null,
    version: t.authorityVersion ?? null,
    epoch: t.authorityEpoch ?? null,
    createOnly: t.createOnly === true,
    saveError: t.saveError ?? null,
  };
}

describe("a classic Save here whose read answers after the tab reloaded into a pump and was told again that its file is gone", () => {
  test("the read found the file, the tab holding a file time: the pump is asked for no Save and the tab stays missing", async () => {
    await classicMissing();
    const { saving } = await saveHere();
    await reloadedPumpedThenMissing();
    const save = vi.spyOn(pumpFor(TAB)!, "save");
    const before = held();

    reads[0]!.answer(answer(PATH, DISK));
    await saving;
    await turns();

    expect(before).toMatchObject({ pumped: true, missing: PATH, savedMtimeNs: "2000" });
    expect({ saves: save.mock.calls.length, writes, creates, prompt: conflictDialog.open, tab: held() })
      .toEqual({ saves: 0, writes: [], creates: 0, prompt: false, tab: before });
  });

  test("the read found the file, the tab holding no file time: no write conflict is asked and the tab stays missing", async () => {
    await classicMissing();
    const { saving } = await saveHere();
    await reloadedPumpedThenMissing({ mtime: null, mtime_ns: null });
    const save = vi.spyOn(pumpFor(TAB)!, "save");
    const before = held();

    reads[0]!.answer(answer(PATH, DISK));
    await saving;
    await turns();

    expect(before).toMatchObject({ pumped: true, missing: PATH, savedMtime: null, savedMtimeNs: null, createOnly: false });
    expect({ saves: save.mock.calls.length, writes, creates, prompt: conflictDialog.open, tab: held() })
      .toEqual({ saves: 0, writes: [], creates: 0, prompt: false, tab: before });
  });

  test("the read found no file: nothing is created, the pump is asked for no Save, and the tab keeps its tokens and its missing state", async () => {
    await classicMissing();
    const { saving } = await saveHere();
    await reloadedPumpedThenMissing();
    const save = vi.spyOn(pumpFor(TAB)!, "save");
    const before = held();

    reads[0]!.fail(gone());
    await saving;
    await turns();

    expect(before).toMatchObject({ pumped: true, missing: PATH, savedMtimeNs: "2000", version: 1, createOnly: false });
    expect({ saves: save.mock.calls.length, writes, creates, prompt: conflictDialog.open, tab: held() })
      .toEqual({ saves: 0, writes: [], creates: 0, prompt: false, tab: before });
  });
});

describe("a classic Save here whose read answers after the tab changed with no pump bound", () => {
  test("the file came back and went again while it read: the read's answer is of the file before, and the tab stays missing with nothing written", async () => {
    await classicMissing(true);
    const { saving } = await saveHere();
    // The watcher's check finds the file back, and its next finds it gone again.
    scheduleMissingFileCheck(TAB, PATH);
    await vi.advanceTimersByTimeAsync(200);
    reads[1]!.answer(answer(PATH, DISK));
    await turns();
    const back = readTab(TAB)!.fileMissing;
    scheduleMissingFileCheck(TAB, PATH);
    await vi.advanceTimersByTimeAsync(200);
    reads[2]!.fail(gone());
    await turns();
    const before = held();

    reads[0]!.answer(answer(PATH, DISK));
    await saving;
    await turns();

    expect({ back, before }).toMatchObject({ back: null, before: { pumped: false, missing: PATH } });
    expect({ writes, creates, prompt: conflictDialog.open, tab: held() }).toEqual({ writes: [], creates: 0, prompt: false, tab: before });
  });

  test("a load began while it read, and failed: the read's answer creates nothing, and the tab stays missing with its tokens", async () => {
    await classicMissing();
    const { saving } = await saveHere();
    // The watcher's check of a tab that reads saved is a load, which fails here and installs nothing.
    vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(500, "read failed"));
    scheduleMissingFileCheck(TAB, PATH);
    await vi.advanceTimersByTimeAsync(200);
    await turns();
    const before = held();

    reads[0]!.fail(gone());
    await saving;
    await turns();

    expect(before).toMatchObject({ pumped: false, missing: PATH, savedMtimeNs: "2000" });
    expect({ loads: vi.mocked(api.readStream).mock.calls.length, writes, creates, tab: held() }).toEqual({ loads: 2, writes: [], creates: 0, tab: before });
  });

  test("a tab with no text of its own, renamed away and back while it read: the read's answer is of the file the first rename took, and nothing is created", async () => {
    resetLayout([blank(TAB, PATH, { savedMtime: null })]);
    markTabFileMissing(TAB);
    await turns();
    const { saving } = await saveHere();
    for (const [from, to] of [[PATH, ELSEWHERE], [ELSEWHERE, PATH]] as const) {
      rekeyTabsForRename(from, to);
      clearMovedTabMissing(TAB);
    }
    const before = held();

    reads[0]!.fail(gone());
    await saving;
    await turns();

    expect(before).toMatchObject({ pumped: false, missing: PATH, createOnly: false });
    expect({ path: readTab(TAB)!.path, writes, creates, tab: held() }).toEqual({ path: PATH, writes: [], creates: 0, tab: before });
  });

  test("a tab that holds text, renamed away and back while it read, is no longer missing, and the read's answer creates nothing (control)", async () => {
    await classicMissing(true);
    const { saving } = await saveHere();
    for (const [from, to] of [[PATH, ELSEWHERE], [ELSEWHERE, PATH]] as const) {
      rekeyTabsForRename(from, to);
      clearMovedTabMissing(TAB);
    }

    reads[0]!.fail(gone());
    await saving;
    await turns();

    expect({ path: readTab(TAB)!.path, missing: readTab(TAB)!.fileMissing, content: readTab(TAB)!.content, writes, creates })
      .toEqual({ path: PATH, missing: null, content: TYPED, writes: [], creates: 0 });
  });
});

describe("a classic Save here whose tab stayed as it was while it read (control)", () => {
  test("the read found no file: the tab's text is created there, create only, and the tab is no longer missing", async () => {
    await classicMissing(true);
    const { saving } = await saveHere();

    reads[0]!.fail(gone());
    await saving;
    await turns();

    expect({ writes, creates, missing: readTab(TAB)!.fileMissing, saved: readTab(TAB)!.saved })
      .toEqual({ writes: [{ path: PATH, content: TYPED, createOnly: true }], creates: 0, missing: null, saved: TYPED });
  });

  test("the read found the file, the tab holding a file time: the tab is no longer missing and saves by that time", async () => {
    await classicMissing(true);
    const { saving } = await saveHere();

    reads[0]!.answer(answer(PATH, DISK));
    await saving;
    await turns();

    expect({ writes, creates, missing: readTab(TAB)!.fileMissing, prompt: conflictDialog.open })
      .toEqual({ writes: [{ path: PATH, content: TYPED, createOnly: false }], creates: 0, missing: null, prompt: false });
  });
});
