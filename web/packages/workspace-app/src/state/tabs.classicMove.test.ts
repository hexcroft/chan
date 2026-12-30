// @vitest-environment jsdom
//
// A classic write of a tab's text (an autosave, a Save, a close's save, a pass queued behind a running save) sends nothing while a move this page asked for takes the tab's path away, whether the move was sent before the write was asked for or while its base was being hashed: the tab keeps its text unsaved, and the text is written once, at the path the tab is at, when the move's answer takes the tab or the move ends. A write that was out while its tab moved, away or away and back, is the tab's no more: its answer, a write conflict, a live session's unflushed write or a late failure changes nothing of the tab, its save line, its prompt or any other tab at the path it went to, and notes no time for the file; a tab of the same life now at another path is told only where the save went. Through the real tab and store modules, with the moves and writes answered by hand.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setFetchImpl } from "../api/transport";
import type { FileResponse, FileWriteResponse, MoveResponse, TransferResponse } from "../api/types";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { fileOps } from "./store.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeTab,
  conflictDialog,
  dismissConflict,
  layout,
  overwriteConflictedTab,
  registerSavedStatSink,
  reloadTabFromDisk,
  reopenClosedTab,
  saveTabByPerson,
  scheduleAutosave,
  setTabContentByPerson,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const PANE = "pane-test";
const ID = "the-tab";
const A = "notes/a.md";
const B = "notes/b.md";
const MOVED = "archive/a.md";
const TOKEN = "1000000000";
const EARLIER = "the save request failed (earlier)";
const LANDED = { mtime: 5, mtime_ns: "5000000005" } as FileWriteResponse;

/// The runner's own process and its timer, read before any test fakes the timers: an unhandled rejection is reported by Node once a real task has run.
const runner = globalThis as unknown as {
  process: {
    on: (event: "unhandledRejection", fn: (reason: unknown) => void) => void;
    off: (event: "unhandledRejection", fn: (reason: unknown) => void) => void;
  };
};
const realSetTimeout = globalThis.setTimeout;

/// A request the page sent, answered by hand.
type Held<R> = { from: string; to: string; answer(response: R): void; fail(reason: unknown): void };
/// A write the files route was asked for: where and what, answered by hand where the test holds it.
type Write = { path: string; text: string; answer(response?: FileWriteResponse): void; fail(reason: unknown): void };

let moves: Held<MoveResponse>[];
let writes: Write[];
/// Whether the next writes wait for the test to answer them, rather than landing at once.
let holdWrites: boolean;
/// The text at each path the files route reads, where a file is there.
let files: Map<string, string>;
let toasts: string[];
/// Each file time a save noted for the tree: path, time and size.
let stats: Array<[string, string | null | undefined, number | undefined]>;
let unregisterStats: () => void = () => {};
/// Every rejection no handler took while the test ran.
const escaped: unknown[] = [];
const onEscape = (reason: unknown): void => void escaped.push(reason);

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  // The tabs here are classic, in a page opted out of live sync.
  localStorage.setItem("chan.docsync", "0");
  workspace.info = { root: "/w", label: "w" } as never;
  moves = [];
  writes = [];
  holdWrites = false;
  files = new Map([[A, "base\n"], [B, "base\n"], [MOVED, "base\n"]]);
  toasts = [];
  stats = [];
  escaped.length = 0;
  runner.process.on("unhandledRejection", onEscape);
  setNotifyHandler((message) => toasts.push(message));
  unregisterStats = registerSavedStatSink((path, mtimeNs, size) => stats.push([path, mtimeNs, size]));
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "list").mockResolvedValue([]);
  vi.spyOn(api, "move").mockImplementation((from, to) => new Promise((resolve, reject) => {
    moves.push({ from, to, answer: resolve, fail: reject });
  }));
  vi.spyOn(api, "fsTransfer").mockImplementation(() => new Promise<TransferResponse>(() => {}));
  // A load the page starts is parked: nothing here reads a file whole.
  vi.spyOn(api, "readStream").mockImplementation(() => new Promise<FileResponse>(() => {}));
  vi.spyOn(api, "read").mockImplementation(async (path) => {
    const text = files.get(path);
    if (text === undefined) throw new ApiError(404, `not found: ${path}`);
    return { path, content: text, mtime: 1, mtime_ns: TOKEN, writable: true } as FileResponse;
  });
  vi.spyOn(api, "write").mockImplementation((path, text) => new Promise((resolve, reject) => {
    const write: Write = { path, text, answer: (response = LANDED) => resolve(response), fail: reject };
    writes.push(write);
    if (!holdWrites) write.answer();
  }));
  resetLayout([]);
});

afterEach(async () => {
  runner.process.off("unhandledRejection", onEscape);
  unregisterStats();
  if (confirmState.open) resolveConfirm(false);
  dismissConflict();
  setFetchImpl(null);
  setNotifyHandler(() => {});
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
  vi.useRealTimers();
});

async function turns(n: number): Promise<void> {
  for (let i = 0; i < n; i += 1) await Promise.resolve();
}

async function settle(): Promise<void> {
  await turns(40);
  flushSync();
  await turns(40);
}

/// Lets one real task run, after which Node reports any rejection no handler took.
function realTick(): Promise<void> {
  return new Promise((resolve) => realSetTimeout(resolve, 0));
}

/// The tab, dirty: its text past the base it read at `A`.
function placeDirty(over: Partial<FileTab> = {}): void {
  resetLayout([fileTab({ id: ID, path: A, mode: "source", content: "mine\n", saved: "base\n", savedMtimeNs: TOKEN, ...over })]);
}

/// Adds a clean tab holding `text` at `path` beside the others, as one opened and read since.
function placeClean(id: string, path: string, text: string): void {
  (layout.nodes[PANE] as LeafNode).tabs.push(fileTab({ id, path, mode: "source", content: text, saved: text, savedMtimeNs: TOKEN }));
}

/// What the tab holds and names: its place, text, base, marks and save line.
function held(id = ID) {
  const t = readTab(id);
  if (t === undefined) return null;
  return {
    path: t.path,
    text: t.content,
    saved: t.saved,
    token: t.savedMtimeNs ?? null,
    version: t.authorityVersion ?? null,
    epoch: t.authorityEpoch ?? null,
    unflushed: t.unresolvedLiveSave === true,
    createOnly: t.createOnly === true,
    saveError: t.saveError ?? null,
  };
}

const AS_PLACED = { path: A, text: "mine\n", saved: "base\n", token: TOKEN, version: null, epoch: null, unflushed: false, createOnly: false, saveError: null };

/// Where each write went and what it carried.
const written = () => writes.map((w) => ({ path: w.path, text: w.text }));

function renamed(from: string, to: string): MoveResponse {
  return { renamed: [[from, to]], rewritten: [], conflicts: [] };
}

/// The file browser moves `from` to `to`: the request is out once this returns.
async function sendMove(from: string, to: string): Promise<{ done: Promise<void>; request: Held<MoveResponse> }> {
  const done = fileOps.moveTo(from, to);
  await settle();
  const request = moves.at(-1);
  expect(request && [request.from, request.to], "fixture: the move is sent").toEqual([from, to]);
  return { done, request: request! };
}

/// The file browser moves `from` to `to`, and the server answers that it moved.
async function moveFile(from: string, to: string): Promise<void> {
  const { done, request } = await sendMove(from, to);
  request.answer(renamed(from, to));
  await done;
  await settle();
  expect(readTab(ID)?.path, "fixture: the tab followed the move").toBe(to);
}

/// The tab's file is moved to `B` and back to `A`, each move answered and done.
async function moveAwayAndBack(): Promise<void> {
  await moveFile(A, B);
  await moveFile(B, A);
}

/// An autosave of the tab comes due.
async function autosave(): Promise<void> {
  scheduleAutosave(PANE, ID);
  await vi.advanceTimersByTimeAsync(800);
  await settle();
}

/// The person's Save of the tab, which nothing awaits.
async function save(): Promise<void> {
  void saveTabByPerson(readTab(ID)!);
  await settle();
}

/// Lets an autosave armed now come due.
async function autosaveWindow(): Promise<void> {
  await vi.advanceTimersByTimeAsync(800);
  await settle();
}

/// Each write goes through the real files client, whose PUT is answered as landed: where each went and what it carried.
function realWrites(): { path: string; text: string }[] {
  vi.mocked(api.write).mockRestore();
  const puts: { path: string; text: string }[] = [];
  setFetchImpl(async (input, init) => {
    if (init?.method !== "PUT") return new Response("{}", { status: 200 });
    const url = new URL(input, "http://page.test");
    puts.push({ path: decodeURIComponent(url.pathname.slice(url.pathname.indexOf("/api/fs/") + "/api/fs/".length)), text: String(init.body) });
    return new Response(JSON.stringify(LANDED), { status: 200 });
  });
  return puts;
}

/// Holds every SHA-256 digest until `release`, so a classic write that names its base by hash waits there before its request is sent.
function holdDigests(): { release(): void; asked(): number } {
  let release: (value: ArrayBuffer) => void = () => {};
  const gate = new Promise<ArrayBuffer>((resolve) => (release = resolve));
  const digest = vi.fn(() => gate);
  vi.stubGlobal("crypto", {
    subtle: { digest },
    randomUUID: crypto.randomUUID.bind(crypto),
    getRandomValues: crypto.getRandomValues.bind(crypto),
  });
  return { release: () => release(new ArrayBuffer(32)), asked: () => digest.mock.calls.length };
}

describe("a classic write asked for while a move of the page's takes the tab's path away", () => {
  test.each([
    ["an autosave, the move's answer taking the tab", "autosave", "answered", MOVED],
    ["a Save, the move refused", "save", "refused", A],
  ] as const)("%s: nothing is written while the move is out, then the text is written once where the tab is", async (_what, how, end, at) => {
    placeDirty();
    const { done, request } = await sendMove("notes", "archive");
    if (how === "autosave") await autosave();
    else await save();
    const meanwhile = { writes: written(), tab: held() };
    if (end === "answered") request.answer(renamed("notes", "archive"));
    else request.fail(new ApiError(409, "conflict"));
    await done;
    await settle();
    await autosaveWindow();

    expect({ meanwhile, after: written(), path: readTab(ID)?.path }).toEqual({
      meanwhile: { writes: [], tab: AS_PLACED },
      after: [{ path: at, text: "mine\n" }],
      path: at,
    });
  });

  test("a close of the tab writes nothing and leaves the tab open; the text is written once where the move's answer takes it", async () => {
    placeDirty();
    const { done, request } = await sendMove("notes", "archive");
    const closing = closeTab(PANE, ID);
    await settle();
    // The close asks before it drops text it could not save; the person keeps the tab.
    if (confirmState.open) resolveConfirm(false);
    await closing;
    await settle();
    // The autosave the close's end arms comes due while the move is still out.
    await autosaveWindow();
    const meanwhile = { writes: written(), tab: held() };
    request.answer(renamed("notes", "archive"));
    await done;
    await settle();
    await autosaveWindow();

    expect({ meanwhile, after: written() }).toEqual({
      meanwhile: { writes: [], tab: AS_PLACED },
      after: [{ path: MOVED, text: "mine\n" }],
    });
  });

  test("a pass queued behind a running Save writes nothing, and the later text is written once where the move's answer takes the tab", async () => {
    placeDirty();
    holdWrites = true;
    await save();
    holdWrites = false;
    expect(setTabContentByPerson(readTab(ID)!, "mine, more\n")).toBe("applied");
    await save();
    const { done, request } = await sendMove("notes", "archive");
    writes[0]!.answer();
    await settle();
    const meanwhile = { writes: written(), saved: readTab(ID)?.saved };
    request.answer(renamed("notes", "archive"));
    await done;
    await settle();
    await autosaveWindow();

    expect({ meanwhile, after: written(), tab: { path: readTab(ID)?.path, saved: readTab(ID)?.saved } }).toEqual({
      meanwhile: { writes: [{ path: A, text: "mine\n" }], saved: "mine\n" },
      after: [{ path: A, text: "mine\n" }, { path: MOVED, text: "mine, more\n" }],
      tab: { path: MOVED, saved: "mine, more\n" },
    });
  });

  test("a Save whose base is being hashed when the move is sent sends nothing, and the text is written once where the move's answer takes the tab", async () => {
    placeDirty();
    const puts = realWrites();
    const digests = holdDigests();
    await save();
    expect(digests.asked(), "fixture: the base is being hashed").toBe(1);
    const { done, request } = await sendMove("notes", "archive");
    digests.release();
    await settle();
    const meanwhile = { puts: [...puts], tab: held() };
    request.answer(renamed("notes", "archive"));
    await done;
    await settle();
    await autosaveWindow();

    expect({ meanwhile, after: puts }).toEqual({
      meanwhile: { puts: [], tab: AS_PLACED },
      after: [{ path: MOVED, text: "mine\n" }],
    });
  });
});

test("a Save whose base is being hashed while the tab's file moves away and back sends nothing, and the tab keeps its text unsaved", async () => {
  placeDirty();
  const puts = realWrites();
  const digests = holdDigests();
  await save();
  expect(digests.asked(), "fixture: the base is being hashed").toBe(1);
  await moveAwayAndBack();
  digests.release();
  await settle();

  expect({ puts, tab: held() }).toEqual({ puts: [], tab: AS_PLACED });
});

describe("the outcome of a Save's write that was out while the tab's file moved away and back", () => {
  test.each([
    ["it landed", (w: Write) => w.answer()],
    ["the write conflict", (w: Write) => w.fail(new ApiError(409, "conflict", { code: "write_conflict", current_mtime: 9, current_mtime_ns: "9000000009" }))],
    ["a live session took it and could not write the file", (w: Write) => w.fail(new ApiError(503, "unflushed", { code: "write_unflushed", authority_version: 12, authority_epoch: "epoch-1" }))],
  ] as const)("where %s, is taken by nothing: the tab keeps its text, base, marks and save line, no prompt opens, nothing is said and no time is noted", async (_what, outcome) => {
    placeDirty({ saveError: EARLIER });
    holdWrites = true;
    await save();
    expect(written(), "fixture: the write is out").toEqual([{ path: A, text: "mine\n" }]);
    await moveAwayAndBack();
    const before = held();
    toasts.length = 0;
    stats.length = 0;
    outcome(writes[0]!);
    await settle();
    await realTick();

    expect({ before, after: held(), prompt: conflictDialog.open, toasts, stats, escaped }).toEqual({
      before: { ...AS_PLACED, saveError: EARLIER },
      after: { ...AS_PLACED, saveError: EARLIER },
      prompt: false,
      toasts: [],
      stats: [],
      escaped: [],
    });
  });
});

test("a Save that lands after a move took its tab off the path says where the save went, keeps the tab unsaved, and hands nothing to a tab opened at that path since", async () => {
  placeDirty();
  holdWrites = true;
  await save();
  await moveFile(A, B);
  placeClean("other", A, "theirs\n");
  toasts.length = 0;
  stats.length = 0;
  writes[0]!.answer();
  await settle();

  expect({ moved: held(), other: { text: readTab("other")?.content, saved: readTab("other")?.saved }, stats, toasts }).toEqual({
    moved: { ...AS_PLACED, path: B },
    other: { text: "theirs\n", saved: "theirs\n" },
    stats: [],
    toasts: [`The save went to ${A}, which the tab left for ${B} while it saved. The tab keeps its text, unsaved at ${B}.`],
  });
});

describe("a write's late failure says nothing on the save line of a tab that moved while it was out", () => {
  test.each([
    ["an autosave's 404, the tab moved to another path", "autosave", 404, "away"],
    ["an autosave's 500, the tab moved to another path", "autosave", 500, "away"],
    ["a Save's 404, the tab moved away and back", "save", 404, "back"],
    ["a Save's 500, the tab moved away and back", "save", 500, "back"],
  ] as const)("%s", async (_what, how, status, moved) => {
    placeDirty();
    holdWrites = true;
    if (how === "autosave") await autosave();
    else await save();
    expect(written(), "fixture: the write is out").toEqual([{ path: A, text: "mine\n" }]);
    if (moved === "away") await moveFile(A, B);
    else await moveAwayAndBack();
    writes[0]!.fail(new ApiError(status, status === 404 ? "not found" : "disk on fire"));
    await settle();
    await realTick();

    expect({ saveError: readTab(ID)?.saveError ?? null, escaped }).toEqual({ saveError: null, escaped: [] });
  });
});

test("a Save that lands after its tab was closed and opened again under its id notes no time, says nothing and leaves the tab opened again as it is", async () => {
  placeDirty();
  holdWrites = true;
  await save();
  const closed = readTab(ID)!.tabLifetimeId;
  await closeTab(PANE, ID, { force: true });
  expect(reopenClosedTab()).toBe(true);
  await settle();
  expect(readTab(ID)?.tabLifetimeId, "fixture: the tab is another life").not.toBe(closed);
  const before = held();
  toasts.length = 0;
  stats.length = 0;
  writes[0]!.answer();
  await settle();

  expect({ after: held(), stats, toasts }).toEqual({ after: before, stats: [], toasts: [] });
});

test("control: with nothing moved, an autosave's failure is said on the save line, and a Save that then lands is taken, noted once and says nothing", async () => {
  placeDirty();
  holdWrites = true;
  await autosave();
  writes[0]!.fail(new ApiError(500, "disk on fire"));
  await settle();
  const failed = readTab(ID)?.saveError;
  holdWrites = false;
  toasts.length = 0;
  stats.length = 0;
  await saveTabByPerson(readTab(ID)!);
  await settle();

  expect({ failed, saved: readTab(ID)?.saved, token: readTab(ID)?.savedMtimeNs, stats, toasts }).toEqual({
    failed: "the save request failed (disk on fire)",
    saved: "mine\n",
    token: "5000000005",
    stats: [[A, "5000000005", 5]],
    toasts: [],
  });
});

describe("an Overwrite's write that fails", () => {
  /// The tab's Save meets the write conflict and the person chooses Overwrite: its write is out, held, once this returns. `clicked` is what the dialog's click awaits.
  async function overwriteOut(): Promise<{ clicked: Promise<void> }> {
    placeDirty();
    holdWrites = true;
    await save();
    writes[0]!.fail(new ApiError(409, "conflict", { code: "write_conflict", current_mtime: 9, current_mtime_ns: "9000000009" }));
    await settle();
    expect(conflictDialog.open, "fixture: the conflict is asked").toBe(true);
    const clicked = overwriteConflictedTab();
    await settle();
    expect(written(), "fixture: Overwrite's write is out").toEqual([{ path: A, text: "mine\n" }, { path: A, text: "mine\n" }]);
    return { clicked };
  }

  /// The person's next Save, which lands: where it went and the base text it named.
  async function nextSave(): Promise<{ path: string; base: unknown }> {
    holdWrites = false;
    await save();
    expect(written(), "fixture: the next Save wrote").toHaveLength(3);
    const call = vi.mocked(api.write).mock.calls[2]!;
    return { path: call[0], base: call[5] };
  }

  const UNFLUSHED_NO_VERSION = () => new ApiError(503, "unflushed", { code: "write_unflushed" });

  test.each([
    ["404", () => new ApiError(404, "not found")],
    ["500", () => new ApiError(500, "disk on fire")],
    ["a live session's unflushed write that names no version", UNFLUSHED_NO_VERSION],
  ] as const)("out while the tab's file moved away and back, with %s: nothing is said on the save line, and the next Save names the base the tab's text descends from", async (_what, failure) => {
    const { clicked } = await overwriteOut();
    await moveAwayAndBack();
    writes[1]!.fail(failure());
    await clicked;
    await settle();
    await realTick();
    const line = readTab(ID)?.saveError ?? null;

    expect({ line, next: await nextSave(), escaped }).toEqual({ line: null, next: { path: A, base: "base\n" }, escaped: [] });
  });

  test("out while a Reload gave the tab the file's text, with 500: nothing is said on the save line of the reloaded tab", async () => {
    const { clicked } = await overwriteOut();
    vi.mocked(api.readStream).mockImplementationOnce(async (path) => ({ path, content: "theirs\n", mtime: 9, mtime_ns: "9000000009", writable: true }) as FileResponse);
    await reloadTabFromDisk(ID);
    await settle();
    expect(readTab(ID)?.content, "fixture: the Reload installed the file's text").toBe("theirs\n");
    writes[1]!.fail(new ApiError(500, "disk on fire"));
    await clicked;
    await settle();

    expect({ line: readTab(ID)?.saveError ?? null, saved: readTab(ID)?.saved }).toEqual({ line: null, saved: "theirs\n" });
  });

  test.each([
    ["500", () => new ApiError(500, "disk on fire"), "the save request failed (disk on fire)"],
    ["a live session's unflushed write that names no version", UNFLUSHED_NO_VERSION, "the save request failed (unflushed)"],
  ] as const)("control: with nothing moved, with %s: the save line says so, and the next Save still writes over by the choice's token, naming no base", async (_what, failure, said) => {
    const { clicked } = await overwriteOut();
    writes[1]!.fail(failure());
    await clicked;
    await settle();
    const line = readTab(ID)?.saveError ?? null;

    expect({ line, next: await nextSave() }).toEqual({ line: said, next: { path: A, base: undefined } });
  });
});
