// @vitest-environment jsdom
//
// Save here of a pumped tab whose file is gone, where the reload that verifies the file at the path cannot end in a pump holding the tab's text: the file read is not editable, the tab's text is over that file's budget, or replica sync was turned off while the reload read. Through the real tab, registry and sync modules in a page with Web Locks. That reload installs nothing: the tab keeps its hub, its pump, its allocator, T as unsaved text, its missing state and its recovery copy, and the outcome says the tab could not load the file, never that T was saved there or that the tab now edits it.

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
import { copyFieldsOf, installRecoveryCopies, needsCopy } from "./recoveryCopies.svelte";
import { hubFor, pumpFor, replicaReadingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  holdsUnsavedText,
  reloadTabFromDisk,
  saveMissingReplicaHere,
  saveTab,
  setTabContentByPerson,
  shownReplicaQuestion,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const REASON = "live editing cannot load this file";

let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  workspace.info = { root: "/w", label: "w" } as never;
  installDocSockets();
  stop = installRecoveryCopies();
  resetLayout([blank(TAB)]);
});

afterEach(async () => {
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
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

/// The texts of the protected copies storage holds for the path.
function protectedTexts(): string[] {
  return storedCopies(PATH).filter((c) => c.lock).map((c) => c.text);
}

/// What must outlive a reload that installed nothing, read from the tab as it stands.
function held() {
  const t = readTab(TAB)!;
  return {
    hub: hubFor(TAB),
    pump: pumpFor(TAB),
    allocator: hubFor(TAB)?.replica().clientId,
    copyId: copyFieldsOf(t.tabLifetimeId).copyId,
    text: hubFor(TAB)?.text(),
    content: t.content,
    saved: t.saved,
    fileMissing: t.fileMissing,
    pumpMissing: replicaReadingOf(t)?.missing,
    unsaved: holdsUnsavedText(t),
    needsCopy: needsCopy(t),
    copies: protectedTexts(),
  };
}

/// The tab live over "hello\n", edited to `text` with the push unanswered, then told its file is gone by its pump and, by a Reload that found no file, by the page.
async function gone(text: string): Promise<void> {
  await load(TAB, "hello\n");
  await settle();
  goLive();
  await settle();
  expect(setTabContentByPerson(readTab(TAB)!, text)).toBe("applied");
  await settle();
  lastDocSocket().deliver({ type: "removed" });
  await settle();
  vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(404, "not found"));
  await reloadTabFromDisk(TAB);
  await settle();
}

/// Save here, then whatever its reload left to settle.
async function saveHere(): Promise<Awaited<ReturnType<typeof saveMissingReplicaHere>>> {
  const result = saveMissingReplicaHere(TAB);
  await settle();
  const end = await result;
  await settle();
  return end;
}

/// The path answers every read after the create with `file`, running `asRead` as the reload's read answers.
function pathHolds(file: FileResponse, asRead: () => void = () => {}): void {
  vi.spyOn(api, "read").mockResolvedValue(file);
  vi.spyOn(api, "readStream").mockImplementation(async () => {
    asRead();
    return file;
  });
}

const T = "hello, a longer text!\n";
const SMALL = 12;

/// Why the reload cannot end in a pump over T: the file the path answers with, and what else happens as the reload reads it.
const cannotLoad = [
  ["a file that is not editable", () => pathHolds(answer(PATH, "other\n", { authority_epoch: L2, max_editable_bytes: undefined }))],
  ["an editable file whose budget the tab's text is over", () => pathHolds(answer(PATH, "other\n", { authority_epoch: L2, max_editable_bytes: SMALL }))],
  ["a file read while chan.replica was turned off", () => pathHolds(answer(PATH, "other\n", { authority_epoch: L2 }), () => localStorage.removeItem("chan.replica"))],
  ["a file read while chan.replica.sync was turned off", () => pathHolds(answer(PATH, "other\n", { authority_epoch: L2 }), () => localStorage.removeItem("chan.replica.sync"))],
] as const;

describe.each([
  ["is refused because the name is taken", () => vi.spyOn(api, "create").mockRejectedValue(new ApiError(409, "exists")), { kind: "exists", probe: { found: "unread", reason: REASON } }],
  ["loses its answer", () => vi.spyOn(api, "create").mockRejectedValue(new UncertainOutcomeError("POST", "/api/fs", 10_000)), { kind: "uncertain", probe: { found: "unread", reason: REASON } }],
  ["lands", () => vi.spyOn(api, "create").mockResolvedValue(undefined), { kind: "not-loaded", reason: REASON }],
] as const)("Save here of a gone file whose create %s", (_what, create, outcome) => {
  test.each(cannotLoad)("and whose path then holds %s keeps the tab's hub, pump, unsaved text, missing state and copy, and says the tab could not load the file", async (_file, file) => {
    await gone(T);
    expect(new TextEncoder().encode(T).length).toBeGreaterThan(SMALL);
    const before = held();
    expect({ pageMissing: before.fileMissing?.path, pumpMissing: before.pumpMissing, unsaved: before.unsaved, needsCopy: before.needsCopy, text: before.text, copies: before.copies })
      .toEqual({ pageMissing: PATH, pumpMissing: true, unsaved: true, needsCopy: true, text: T, copies: [T] });
    create();
    file();
    const since = docSockets.length;

    const result = await saveHere();
    await vi.advanceTimersByTimeAsync(5_000);
    await settle();
    const after = held();

    expect({
      result,
      sameHub: after.hub === before.hub,
      samePump: after.pump === before.pump,
      allocator: after.allocator === before.allocator && after.copyId === before.copyId,
      text: after.text,
      content: after.content,
      savedIsT: after.saved === T,
      saved: after.saved === before.saved,
      pageMissing: after.fileMissing,
      pumpMissing: after.pumpMissing,
      unsaved: after.unsaved,
      needsCopy: after.needsCopy,
      copies: after.copies,
      question: shownReplicaQuestion(TAB),
      dialed: docSockets.length - since,
      loading: readTab(TAB)!.loading,
    }).toEqual({
      result: outcome,
      sameHub: true,
      samePump: true,
      allocator: true,
      text: T,
      content: T,
      savedIsT: false,
      saved: true,
      pageMissing: before.fileMissing,
      pumpMissing: true,
      unsaved: true,
      needsCopy: true,
      copies: [T],
      question: null,
      dialed: 0,
      loading: false,
    });
  });
});

describe("Save here of a gone file whose reload reads a file that is not editable", () => {
  const unloadable = answer(PATH, "other\n", { authority_epoch: L2, max_editable_bytes: undefined });
  let finish = (): void => {};

  /// The create is refused as taken, and the reload's read of the path waits for `finish`.
  function readWaits(): void {
    vi.spyOn(api, "create").mockRejectedValue(new ApiError(409, "exists"));
    vi.spyOn(api, "read").mockResolvedValue(unloadable);
    vi.spyOn(api, "readStream").mockImplementation(() => new Promise((resolve) => (finish = () => resolve(unloadable))));
  }

  test("with a save asked for while it read: the save's word that the file is still loading is gone once the reload ends", async () => {
    await gone(T);
    readWaits();

    const saving = saveMissingReplicaHere(TAB);
    await settle();
    await saveTab(readTab(TAB)!);
    const during = readTab(TAB)!.error;
    finish();
    const result = await saving;

    expect({ result, during, after: readTab(TAB)!.error, text: hubFor(TAB)?.text() })
      .toEqual({ result: { kind: "exists", probe: { found: "unread", reason: REASON } }, during: "file is still loading", after: null, text: T });
  });

  test("keeps what the person typed while it read, stored as the tab's copy before the reload ends", async () => {
    await gone(T);
    const before = held();
    readWaits();
    const typed = `${T}and more\n`;

    const saving = saveMissingReplicaHere(TAB);
    await settle();
    expect(setTabContentByPerson(readTab(TAB)!, typed)).toBe("applied");
    const whileReading = protectedTexts();
    finish();
    const result = await saving;
    // Read at once, with no turn or timer for a later write of the copy.
    const after = held();

    expect({ result, whileReading, sameHub: after.hub === before.hub, samePump: after.pump === before.pump, text: after.text, unsaved: after.unsaved, needsCopy: after.needsCopy, copies: after.copies })
      .toEqual({
        result: { kind: "exists", probe: { found: "unread", reason: REASON } },
        whileReading: [T],
        sameHub: true,
        samePump: true,
        text: typed,
        unsaved: true,
        needsCopy: true,
        copies: [typed],
      });
  });
});
