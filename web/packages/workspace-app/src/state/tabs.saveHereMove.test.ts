// @vitest-environment jsdom
//
// What a move of the page's does, at its answer, to the missing state of a tab it took along. A tab a pump holds keeps the state, whether or not its pump has seen the file go and whether a Save here of it is out, has ended or was never asked: the tab then names the path it is now at, takes no classic unsaved mark, and keeps its hub, pump, text and recovery copy, whichever of the move and a Save here's read answers first, and across a second move. A classic tab that holds text is no longer missing and keeps that text unsaved. The Close of the missing state then closes the tab where it now is, with its text kept on this device and offered when that path opens again, and a move that lands while the close waits stops it. Through the real tab, registry and store modules in a page with Web Locks, with the move made by the file operations and every read answered by hand.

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
import { answer, blank, goLive, installDocSockets, lastDocSocket, load, proveGone, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { setNotifyHandler } from "./notify.svelte";
import { copyOffers } from "./recoveryOffers.svelte";
import { fileOps, reconcileWorkspaceRootAvailability } from "./store.svelte";
import { hubFor, pumpBindingOf, pumpFor, replicaReadingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeMissingReplicaTab,
  markTabFileMissing,
  openFileTabs,
  openInPane,
  reopenClosedTab,
  saveMayComplete,
  saveMissingReplicaHere,
  setTabContentByPerson,
  type ReplicaSaveHere,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const PANE = "pane-test";
const TAB = "moved-tab";
const A = "notes/a.md";
const B = "notes/b.md";
const T = "hello!\n";
const MOVED_UNDER_TEXT = "the file the move brought here may hold other text; a save meets it as a conflict";

/// The reads of whole files the page asks for, each answered by hand.
type Read = { path: string; answer(content: string): void; fail(reason: unknown): void };
let reads: Read[];
/// Where the file is on the server: the listing names it there.
let file: string;
/// Ends a move held back by `holdMove`.
let finishMove: () => void;
/// Ends a listing held back by `holdListing`.
let finishListing: () => void;
let notes: string[];
let stop: () => void = () => {};

beforeEach(async () => {
  vi.useFakeTimers();
  localStorage.clear();
  workspace.info = { root: "/w", label: "w" } as never;
  reads = [];
  file = A;
  finishMove = () => {};
  finishListing = () => {};
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
  stop = installRecovery();
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "move").mockImplementation(async (from, to) => {
    file = to;
    // The server names the item it moved with no intent recorded, which a pumped tab follows as a rename.
    return { renamed: [[from, to]], conflicts: [], rewritten: [], items: [{ from: { root: "workspace", path: from }, to: { root: "workspace", path: to }, intent_id: null }] };
  });
  vi.spyOn(api, "list").mockImplementation(async () => [{ path: file, is_dir: false, size: T.length, mtime: 3 }]);
  // The file browser has listed the root, with the file at A.
  await reconcileWorkspaceRootAvailability();
});

afterEach(async () => {
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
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

/// From here on every read waits in `reads` for its answer.
function park(): void {
  reads = [];
  vi.spyOn(api, "readStream").mockImplementation((path) => new Promise((resolve, reject) => {
    reads.push({ path, answer: (content) => resolve(answer(path, content)), fail: reject });
  }));
}

/// The next move the page asks for is answered only at `finishMove`.
function holdMove(): void {
  vi.mocked(api.move).mockImplementationOnce((from, to) => new Promise((resolve) => {
    finishMove = () => {
      file = to;
      resolve({ renamed: [[from, to]], conflicts: [], rewritten: [], items: [{ from: { root: "workspace", path: from }, to: { root: "workspace", path: to }, intent_id: null }] });
    };
  }));
}

/// The next listing the page asks for, the one a move makes once the server has answered it, is answered only at `finishListing`.
function holdListing(): void {
  vi.mocked(api.list).mockImplementationOnce(() => new Promise((resolve) => {
    finishListing = () => resolve([{ path: file, is_dir: false, size: T.length, mtime: 3 }]);
  }));
}

async function move(from: string, to: string): Promise<void> {
  await fileOps.moveTo(from, to);
  expect({ tab: readTab(TAB)!.path, file }).toEqual({ tab: to, file: to });
  await settle();
}

/// What the tab holds: its path, hub and pump, its text, both missing states, the classic unsaved mark with its line, whether a write of its text is out (a Save here until its read has ended), and its recovery copies, wherever the registry keeps them.
function held() {
  const t = readTab(TAB)!;
  return {
    path: t.path,
    hub: hubFor(TAB),
    pump: pumpFor(TAB),
    text: hubFor(TAB)?.text(),
    content: t.content,
    pageMissing: t.fileMissing === null ? null : { ...t.fileMissing },
    pumpMissing: replicaReadingOf(t)?.missing,
    classicMark: t.unresolvedLiveSave === true,
    saveError: t.saveError ?? null,
    writeOut: saveMayComplete(t.tabLifetimeId),
    copies: [...storedCopies(A), ...storedCopies(B)].filter((c) => c.lock).map((c) => c.text),
    loading: t.loading,
  };
}

describe("a missing tab a pump holds, at the answer of a move that took it along", () => {
  beforeEach(() => {
    resetLayout([blank(TAB, A)]);
  });

  /// The tab live over "hello\n", edited to T with the push unanswered. `removed`: its pump is then told that its file is gone.
  async function pumped(removed: boolean): Promise<void> {
    await load(TAB, "hello\n");
    await settle();
    goLive();
    await settle();
    expect(setTabContentByPerson(readTab(TAB)!, T)).toBe("applied");
    await settle();
    if (removed) await proveGone(TAB, () => lastDocSocket().deliver({ type: "removed" }), settle);
    await settle();
  }

  /// The page hears that the file is gone, and a Save here goes out with every read parked. The Save here's end comes wrapped, so that awaiting this does not wait for it.
  async function saveHere(): Promise<{ saving: Promise<ReplicaSaveHere> }> {
    markTabFileMissing(TAB);
    await settle();
    park();
    const saving = saveMissingReplicaHere(TAB);
    await settle();
    return { saving };
  }

  const KEPT = { path: B, text: T, content: T, pageMissing: { path: B }, classicMark: false, saveError: null, copies: [T], loading: false };

  test.each([200, 404, 500] as const)(
    "a pump that has not seen the file go, the read of its Save here out and answering %i after the move: the tab stays missing where it now is",
    async (old) => {
      await pumped(false);
      vi.spyOn(api, "create").mockResolvedValue(undefined);
      const { saving } = await saveHere();
      const before = held();
      expect({ reads: reads.map((r) => r.path), pumpMissing: before.pumpMissing, pageMissing: before.pageMissing }).toMatchObject({
        reads: [A], pumpMissing: false, pageMissing: { path: A },
      });

      await move(A, B);
      const moved = held();
      if (old === 200) reads[0]!.answer(T);
      else reads[0]!.fail(new ApiError(old, old === 404 ? "not found" : "late failure"));
      const result = await saving;
      await settle();
      const after = held();

      expect(moved).toMatchObject({ ...KEPT, pumpMissing: false });
      expect({ result, reads: reads.map((r) => r.path) }).toEqual({ result: { kind: "not-loaded", reason: "the tab changed meanwhile" }, reads: [A] });
      expect(after).toMatchObject({ ...KEPT, pumpMissing: false });
      expect(after.hub).toBe(before.hub);
      expect(after.pump).toBe(before.pump);
    },
  );

  test("a pump that has not seen the file go, the create of its Save here out: the tab stays missing where it now is, and nothing is read", async () => {
    await pumped(false);
    let created = (): void => {};
    vi.spyOn(api, "create").mockImplementation(() => new Promise<void>((resolve) => (created = resolve)));
    const { saving } = await saveHere();
    const before = held();
    expect({ creates: vi.mocked(api.create).mock.calls, reads: reads.length }).toEqual({ creates: [[A, false, T]], reads: 0 });

    await move(A, B);
    const moved = held();
    created();
    const result = await saving;
    await settle();
    const after = held();

    expect(moved).toMatchObject({ ...KEPT, pumpMissing: false });
    expect({ result, reads: reads.length }).toEqual({ result: { kind: "not-loaded", reason: "the tab changed meanwhile" }, reads: 0 });
    expect(after).toMatchObject({ ...KEPT, pumpMissing: false });
    expect(after.hub).toBe(before.hub);
    expect(after.pump).toBe(before.pump);
  });

  test.each([
    [404, "the tab changed meanwhile"],
    [500, "reading it failed (late failure)"],
  ] as const)(
    "a pump that says the file is gone, the read of its Save here answering %i before the move does: the tab stays missing where it now is",
    async (old, reason) => {
      await pumped(true);
      vi.spyOn(api, "create").mockResolvedValue(undefined);
      const { saving } = await saveHere();
      const before = held();
      holdMove();
      const moving = fileOps.moveTo(A, B);
      await settle();
      reads[0]!.fail(new ApiError(old, old === 404 ? "not found" : "late failure"));
      const result = await saving;
      await settle();
      const answered = held();

      finishMove();
      await moving;
      await settle();
      await vi.advanceTimersByTimeAsync(2_000);
      await settle();
      const after = held();

      expect({ result, answered }).toMatchObject({
        result: { kind: "not-loaded", reason },
        answered: { path: A, pageMissing: { path: A }, pumpMissing: true, text: T, copies: [T] },
      });
      expect({ reads: reads.map((r) => r.path), after }).toMatchObject({ reads: [A], after: { ...KEPT, pumpMissing: true } });
      expect(after.hub).toBe(before.hub);
      expect(after.pump).toBe(before.pump);
    },
  );

  /// The Close of the missing state, its timers advancing until it ends.
  async function close(closing = closeMissingReplicaTab(PANE, TAB)): Promise<"closed" | "kept"> {
    let done = false;
    void closing.finally(() => (done = true));
    for (let i = 0; i < 100 && !done; i += 1) await vi.advanceTimersByTimeAsync(50);
    const result = await closing;
    await settle();
    return result;
  }

  /// The texts the copies under `path` keep, written under their id's lock.
  const kept = (path: string) => storedCopies(path).filter((c) => c.lock).map((c) => c.text);

  // The reopened tab loads the file at the path it was closed at, and that load's sweep takes the copy the close kept there: the text is the tab's again, unconfirmed, with nothing left to offer.
  test("after a move that displaced its Save here's read: Close closes the tab, and its text comes back when the tab is reopened at the path it went to", async () => {
    await pumped(true);
    vi.spyOn(api, "create").mockResolvedValue(undefined);
    const { saving } = await saveHere();
    await move(A, B);
    reads[0]!.fail(new ApiError(404, "not found"));
    await saving;
    await settle();
    expect(held()).toMatchObject({ ...KEPT, pumpMissing: true });

    const result = await close();
    const closed = { result, open: readTab(TAB) !== undefined, notes: notes.filter((n) => n.startsWith("Close stopped")), a: kept(A), b: kept(B) };
    // The tab opens again at the path it was closed at, and a new tab opens at the path it left.
    expect(reopenClosedTab()).toBe(true);
    await settle();
    reads.filter((r) => r.path === B).at(-1)!.answer("hello\n");
    await settle();
    void openInPane(PANE, A, { mode: "source" });
    await settle();
    reads.filter((r) => r.path === A).at(-1)!.fail(new ApiError(404, "not found"));
    await settle();
    const back = (path: string) => openFileTabs().filter((t) => t.path === path)
      .map((t) => ({ content: t.content, pump: pumpBindingOf(t) !== null, offers: copyOffers(t.tabLifetimeId).map((o) => o.text) }));

    expect(closed).toEqual({ result: "closed", open: false, notes: [], a: [], b: [T] });
    expect({ b: back(B), a: back(A) }).toEqual({ b: [{ content: T, pump: true, offers: [] }], a: [{ content: "", pump: false, offers: [] }] });
  });

  test.each([
    ["one move", [[A, B]], B],
    ["a move away and back", [[A, B], [B, A]], A],
  ] as const)("%s landing while the Close waits for a Save here's create: the close stops, and the tab keeps its text and its copy", async (_name, trip, at) => {
    await pumped(true);
    let created = (): void => {};
    vi.spyOn(api, "create").mockImplementation(() => new Promise<void>((resolve) => (created = resolve)));
    const { saving } = await saveHere();
    const before = held();
    const closing = closeMissingReplicaTab(PANE, TAB);
    await settle();
    for (const [from, to] of trip) await move(from, to);
    created();
    const saved = await saving;
    const result = await close(closing);

    expect({ saved, result, open: readTab(TAB) !== undefined, notes: notes.filter((n) => n.startsWith("Close stopped")) }).toEqual({
      saved: { kind: "not-loaded", reason: "the tab changed meanwhile" },
      result: "kept",
      open: true,
      notes: ["Close stopped: the tab changed and stayed open."],
    });
    const after = held();
    expect(after).toMatchObject({ path: at, text: T, content: T, pumpMissing: true, copies: [T] });
    expect(after.hub).toBe(before.hub);
    expect(after.pump).toBe(before.pump);
  });

  test.each([
    [404, "the tab changed meanwhile"],
    [500, "reading it failed (late failure)"],
  ] as const)(
    "a pump that has not seen the file go, the read of its Save here answering %i once the server has moved the file and before the page has followed: the tab stays missing where it now is",
    async (old, reason) => {
      await pumped(false);
      vi.spyOn(api, "create").mockResolvedValue(undefined);
      const { saving } = await saveHere();
      const before = held();
      holdListing();
      const moving = fileOps.moveTo(A, B);
      await settle();
      // The server has made the move, and the page still lists before it follows.
      const out = { moves: vi.mocked(api.move).mock.calls, file, tab: readTab(TAB)!.path };
      reads[0]!.fail(new ApiError(old, old === 404 ? "not found" : "late failure"));
      const result = await saving;
      await settle();
      const answered = held();

      finishListing();
      await moving;
      await settle();
      await vi.advanceTimersByTimeAsync(2_000);
      await settle();
      const after = held();

      expect({ out, result, answered }).toMatchObject({
        out: { moves: [[A, B]], file: B, tab: A },
        result: { kind: "not-loaded", reason },
        answered: { path: A, pageMissing: { path: A }, pumpMissing: false, writeOut: false, text: T, copies: [T] },
      });
      expect({ reads: reads.map((r) => r.path), after }).toMatchObject({ reads: [A], after: { ...KEPT, pumpMissing: false, writeOut: false } });
      expect(after.hub).toBe(before.hub);
      expect(after.pump).toBe(before.pump);
    },
  );

  test.each([200, 404, 500] as const)(
    "a pump that has not seen the file go, the read of its Save here answering %i between a move away and the move back: the tab stays missing where it is again",
    async (old) => {
      await pumped(false);
      vi.spyOn(api, "create").mockResolvedValue(undefined);
      const { saving } = await saveHere();
      const before = held();
      await move(A, B);
      if (old === 200) reads[0]!.answer(T);
      else reads[0]!.fail(new ApiError(old, old === 404 ? "not found" : "late failure"));
      const result = await saving;
      await settle();
      const between = held();

      await move(B, A);
      const after = held();

      expect({ result, between }).toMatchObject({
        result: { kind: "not-loaded", reason: "the tab changed meanwhile" },
        between: { ...KEPT, pumpMissing: false, writeOut: false },
      });
      expect({ reads: reads.map((r) => r.path), after }).toMatchObject({
        reads: [A],
        after: { path: A, text: T, content: T, pageMissing: { path: A }, pumpMissing: false, classicMark: false, saveError: null, writeOut: false, copies: [T], loading: false },
      });
      expect(after.hub).toBe(before.hub);
      expect(after.pump).toBe(before.pump);
    },
  );

  test("a pump that has not seen the file go, with no Save here asked: the tab stays missing where it now is, with no classic unsaved mark", async () => {
    await pumped(false);
    markTabFileMissing(TAB);
    await settle();
    const before = held();

    await move(A, B);
    const after = held();

    expect(before).toMatchObject({ pageMissing: { path: A }, pumpMissing: false, classicMark: false, writeOut: false });
    expect(after).toMatchObject({ path: B, text: T, content: T, pageMissing: { path: B }, pumpMissing: false, classicMark: false, saveError: null, writeOut: false, loading: false });
    expect(after.hub).toBe(before.hub);
    expect(after.pump).toBe(before.pump);
  });
});

describe("a missing classic tab that holds text, at the answer of a move that took it along", () => {
  test("it is no longer missing, and its text, which may be its only copy, is kept unsaved", async () => {
    resetLayout([fileTab({ id: TAB, path: A, content: "kept", saved: "kept", savedMtime: 7, mode: "source", fileMissing: { path: A, fragment: null } })]);

    await move(A, B);

    expect({ pumped: replicaReadingOf(readTab(TAB)!) !== null, tab: readTab(TAB) }).toMatchObject({
      pumped: false,
      tab: { path: B, content: "kept", saved: "kept", savedMtime: 7, fileMissing: null, unresolvedLiveSave: true, saveError: MOVED_UNDER_TEXT, loading: false },
    });
  });
});
