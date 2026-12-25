// @vitest-environment jsdom
//
// A tab a pump holds whose file went shows the missing-file state, with Save here, Find and Close. A Save here whose create landed reads the path once more, and a move of the page's can take the tab away, or away and back, while that read is out: the read is then of the path the file left, so its answer, whatever it is, installs nothing and the Save here says the file was saved and the tab could not load it again. The tab must still show the missing-file state then, naming the path it is now at with its actions offered, and never the editor alone over a pump that sends nothing. That holds whether or not the tab's pump has seen the file go, and where the read ends before the page has followed the move or between a move away and the move back. Its Save here writes where the tab now is, and its Close closes the tab with its text kept on this device. Mounted, through the real editor, store and tab modules in a page with Web Locks, with the move made by the file operations and every read answered by hand.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

import { EditorView } from "@codemirror/view";
import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";

vi.mock("../state/caretIndex");

import FileEditorTab from "./FileEditorTab.svelte";
import { settleLocks } from "../__tests__/fakeLocks";
import { storedCopies } from "../__tests__/recoveryStorage";
import { answer, blank, docSockets, goLive, installDocSockets, lastDocSocket, load, proveGone, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { installEditorDom } from "../__tests__/wysiwyg";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { setNotifyHandler } from "../state/notify.svelte";
import { installRecoveryCopies } from "../state/recoveryCopies.svelte";
import { fileOps, reconcileWorkspaceRootAvailability, searchPanel } from "../state/store.svelte";
import { hubFor, pumpFor, replicaReadingOf, resetTabDocsForTests } from "../state/tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, markTabFileMissing, setTabContentByPerson } from "../state/tabs.svelte";
import { workspace } from "../state/workspace.svelte";

installEditorDom();

const TAB = "pumped-tab";
const A = "notes/a.md";
const B = "notes/b.md";
const T = "hello!\n";
const STILL = "Your text is still in this tab.";

/// The reads of whole files the page asks for, each answered by hand.
type Read = { path: string; answer(content: string): void; fail(reason: unknown): void };
let reads: Read[];
let notes: string[];
/// Where the file is on the server: the listing names it there.
let file: string;
let target: HTMLElement;
let mounted: ReturnType<typeof mount> | null = null;
/// Ends a listing held back by `holdListing`.
let finishListing: () => void;
let stop: () => void = () => {};

beforeEach(async () => {
  vi.useFakeTimers();
  localStorage.clear();
  workspace.info = { root: "/w", label: "w" } as never;
  notes = [];
  reads = [];
  file = A;
  finishListing = () => {};
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
  stop = installRecoveryCopies();
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "move").mockImplementation(async (from, to) => {
    file = to;
    // The server names the item it moved with no intent recorded, which a pumped tab follows as a rename.
    return { renamed: [[from, to]], conflicts: [], rewritten: [], items: [{ from: { root: "workspace", path: from }, to: { root: "workspace", path: to }, intent_id: null }] };
  });
  vi.spyOn(api, "list").mockImplementation(async () => [{ path: file, is_dir: false, size: T.length, mtime: 3 }]);
  // The file browser has listed the root, with the file at A.
  await reconcileWorkspaceRootAvailability();
  resetLayout([blank(TAB, A)]);
  target = document.createElement("div");
  document.body.append(target);
});

afterEach(async () => {
  if (mounted !== null) await unmount(mounted);
  mounted = null;
  document.body.innerHTML = "";
  searchPanel.open = false;
  searchPanel.query = "";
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

/// The next listing the page asks for, the one a move makes once the server has answered it, is answered only at `finishListing`.
function holdListing(): void {
  vi.mocked(api.list).mockImplementationOnce(() => new Promise((resolve) => {
    finishListing = () => resolve([{ path: file, is_dir: false, size: T.length, mtime: 3 }]);
  }));
}

/// The tab live over "hello\n" and mounted, edited to T with the push unanswered. `removed`: its pump is then told that its file is gone.
async function edited(removed: boolean): Promise<void> {
  await load(TAB, "hello\n");
  await settle();
  goLive();
  await settle();
  mounted = mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } });
  await settle();
  expect(setTabContentByPerson(readTab(TAB)!, T)).toBe("applied");
  await settle();
  if (removed) await proveGone(TAB, () => lastDocSocket().deliver({ type: "removed" }), settle);
  await settle();
}

function button(within: string, label: string): HTMLButtonElement | undefined {
  return [...target.querySelectorAll<HTMLButtonElement>(`${within} button`)].find((b) => b.textContent?.trim() === label);
}

async function press(within: string, label: string): Promise<void> {
  button(within, label)?.click();
  await settle();
}

/// How the person came to a Save here whose read is out on a tab the page, too, holds missing: the page heard first and the missing-file state's own Save here was pressed, or the banner's was pressed and the page heard while it read, which stops the tab reading as loading with the read still out.
const WAYS = [
  ["the missing-file state's Save here", async () => {
    markTabFileMissing(TAB);
    await settle();
    await press(".missing-actions", "Save here");
  }],
  ["the banner's Save here, the page then hearing the file is gone", async () => {
    await press(".recovery-banner", "Save here");
    markTabFileMissing(TAB);
    await settle();
  }],
] as const;

/// A Save here of the tab whose create landed and whose read of the path is out.
async function savingHere(pressed: () => Promise<void>, removed = true): Promise<void> {
  await edited(removed);
  vi.spyOn(api, "create").mockResolvedValue(undefined);
  park();
  await pressed();
  expect({ reads: reads.map((r) => r.path), creates: vi.mocked(api.create).mock.calls }).toEqual({ reads: [A], creates: [[A, false, T]] });
}

async function move(trip: readonly (readonly [string, string])[]): Promise<void> {
  for (const [from, to] of trip) {
    await fileOps.moveTo(from, to);
    expect({ tab: readTab(TAB)!.path, file }).toEqual({ tab: to, file: to });
    await settle();
  }
}

/// The answer of the read the move displaced: the file's text, no file, or a failure.
async function answerOld(code: number): Promise<void> {
  if (code === 200) reads[0]!.answer(T);
  else reads[0]!.fail(new ApiError(code, code === 404 ? "not found" : "late failure"));
  await settle();
  await vi.advanceTimersByTimeAsync(2_000);
  await settle();
}

/// What the tab's body shows: the missing-file state with the path it names and the actions it offers enabled, the banner's actions, and the editor where one shows.
function body() {
  const state = target.querySelector<HTMLElement>(".missing-file-state");
  const content = target.querySelector<HTMLElement>(".cm-content");
  return {
    missing: state === null ? null : {
      path: state.querySelector(".missing-path")?.textContent ?? null,
      actions: [...state.querySelectorAll<HTMLButtonElement>(".missing-actions button")].filter((b) => !b.disabled).map((b) => b.textContent?.trim()),
    },
    editor: content === null ? null : EditorView.findFromDOM(content)?.state.doc.toString() ?? null,
  };
}

/// The tab's save line, where one shows.
function saveLine(): string | null {
  return target.querySelector(".editor-toolbar .error")?.textContent?.trim() ?? null;
}

/// What the tab holds: its hub and pump, its text, both missing states, the classic unsaved mark, and its recovery copies, wherever the registry keeps them.
function held() {
  const t = readTab(TAB)!;
  return {
    hub: hubFor(TAB),
    pump: pumpFor(TAB),
    text: hubFor(TAB)?.text(),
    content: t.content,
    pageMissing: t.fileMissing?.path ?? null,
    pumpMissing: replicaReadingOf(t)?.missing,
    classicMark: t.unresolvedLiveSave === true,
    saveError: t.saveError ?? null,
    copies: [...storedCopies(A), ...storedCopies(B)].filter((c) => c.lock).map((c) => c.text),
    loading: t.loading,
  };
}

const NOT_LOADED = `Saved to ${A}, but this tab could not load it again: the tab changed meanwhile. ${STILL}`;
const ACTIONS = ["Save here", "Find", "Download", "Close"];
const ONE = [[A, B]] as const;
const BACK = [[A, B], [B, A]] as const;
const TRIPS = [["one move", ONE], ["a move away and back", BACK]] as const;
const OLD = [200, 404, 500] as const;
const CASES = WAYS.flatMap(([how, pressed]) => TRIPS.flatMap(([name, trip]) => OLD.map((old) => [how, name, old, pressed, trip] as const)));

describe("a missing tab a pump holds, moved while its Save here reads the path", () => {
  test.each(CASES)("%s, %s, the read answering %i: the tab still shows its file missing, with Save here, Find and Close", async (_how, _name, old, pressed, trip) => {
    await savingHere(pressed);
    const before = held();
    await move(trip);
    const at = trip.at(-1)![1];
    const moved = { held: held(), body: body() };
    const sockets = docSockets.length;
    await answerOld(old);
    const after = held();

    expect(before).toMatchObject({ text: T, content: T, pageMissing: A, pumpMissing: true, classicMark: false, saveError: null, copies: [T] });
    // The move left the state up, naming the path the tab went to; its Save here stays busy until the read it waits for ends.
    expect(moved.body).toEqual({ missing: { path: at, actions: ["Find", "Download", "Close"] }, editor: null });
    expect(moved.held).toMatchObject({ text: T, pageMissing: at, pumpMissing: true, classicMark: false, saveError: null, copies: [T] });
    expect({ notes: notes.filter((n) => n.startsWith("Saved")), reads: reads.map((r) => r.path), sockets: docSockets.length - sockets, body: body() }).toEqual({
      notes: [NOT_LOADED],
      reads: [A],
      sockets: 0,
      body: { missing: { path: at, actions: ACTIONS }, editor: null },
    });
    expect(after).toMatchObject({ text: T, content: T, pageMissing: at, pumpMissing: true, classicMark: false, saveError: null, copies: [T], loading: false });
    expect(after.hub).toBe(before.hub);
    expect(after.pump).toBe(before.pump);
  });

  test.each(TRIPS)("%s: Save here pressed again creates at the path the tab is now at, and the tab edits the file found there", async (_name, trip) => {
    await savingHere(WAYS[0][1]);
    await move(trip);
    const at = trip.at(-1)![1];
    await answerOld(404);
    expect(body()).toEqual({ missing: { path: at, actions: ACTIONS }, editor: null });
    // The file the first create made is where the move took it, so the name is taken.
    vi.mocked(api.create).mockRejectedValue(new ApiError(409, "exists"));

    await press(".missing-actions", "Save here");
    const asked = { creates: vi.mocked(api.create).mock.calls, reads: reads.map((r) => r.path) };
    reads.at(-1)!.answer(T);
    await settle();
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect({ asked, note: notes.at(-1), body: body(), missing: readTab(TAB)!.fileMissing, text: hubFor(TAB)?.text() }).toEqual({
      asked: { creates: [[A, false, T], [at, false, T]], reads: [A, at] },
      note: `${at} already holds this tab's text. The tab now edits that file.`,
      body: { missing: null, editor: T },
      missing: null,
      text: T,
    });
  });

  test.each([
    [WAYS[0][0], 200, WAYS[0][1]],
    [WAYS[0][0], 404, WAYS[0][1]],
    [WAYS[0][0], 500, WAYS[0][1]],
    [WAYS[1][0], 404, WAYS[1][1]],
  ] as const)("%s, one move, the read answering %i: Close closes the tab, with its text kept on this device at the path the tab went to", async (_how, old, pressed) => {
    await savingHere(pressed);
    await move(ONE);
    await answerOld(old);
    expect(body()).toEqual({ missing: { path: B, actions: ACTIONS }, editor: null });

    await press(".missing-actions", "Close");
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect({
      open: readTab(TAB) !== undefined,
      stopped: notes.filter((n) => n.startsWith("Close stopped")),
      left: storedCopies(A).map((c) => c.text),
      kept: storedCopies(B).filter((c) => c.lock).map((c) => c.text),
    }).toEqual({ open: false, stopped: [], left: [], kept: [T] });
  });

  test("a move away and back: Find opens the search and Close closes the tab with its text kept on this device", async () => {
    await savingHere(WAYS[0][1]);
    await move(BACK);
    await answerOld(500);
    expect(body()).toEqual({ missing: { path: A, actions: ACTIONS }, editor: null });

    await press(".missing-actions", "Find");
    const search = searchPanel.open;
    await press(".missing-actions", "Close");
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect({ search, open: readTab(TAB) !== undefined, copies: storedCopies(A).map((c) => c.text) }).toEqual({ search: true, open: false, copies: [T] });
  });
});

describe("a missing tab whose pump has not seen the file go, moved around the end of its Save here", () => {
  /// What the Save here says once its read has ended with nothing installed.
  const said = (reason: string) => `Saved to ${A}, but this tab could not load it again: ${reason}. ${STILL}`;
  const KEPT = { text: T, content: T, pumpMissing: false, classicMark: false, saveError: null, copies: [T], loading: false };

  /// A move of A to B whose listing waits, the Save here's read answering `old` meanwhile: the server has moved the file and the page has not followed yet.
  async function readEndsBeforeThePageFollows(old: 404 | 500): Promise<void> {
    await savingHere(WAYS[0][1], false);
    holdListing();
    const moving = fileOps.moveTo(A, B);
    await settle();
    expect({ moves: vi.mocked(api.move).mock.calls, file, tab: readTab(TAB)!.path }).toEqual({ moves: [[A, B]], file: B, tab: A });
    reads[0]!.fail(new ApiError(old, old === 404 ? "not found" : "late failure"));
    await settle();
    finishListing();
    await moving;
    await settle();
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();
  }

  test.each([
    [404, "the tab changed meanwhile"],
    [500, "reading it failed (late failure)"],
  ] as const)("the read answering %i before the page has followed the move: the tab shows its file missing where it now is, with Save here, Find and Close", async (old, reason) => {
    await readEndsBeforeThePageFollows(old);

    expect({ notes: notes.filter((n) => n.startsWith("Saved")), reads: reads.map((r) => r.path), body: body(), line: saveLine() }).toEqual({
      notes: [said(reason)],
      reads: [A],
      body: { missing: { path: B, actions: ACTIONS }, editor: null },
      line: null,
    });
    expect(held()).toMatchObject({ ...KEPT, pageMissing: B });
  });

  test.each(OLD)("the read answering %i between a move away and the move back: the tab shows its file missing where it is again, with Save here, Find and Close", async (old) => {
    await savingHere(WAYS[0][1], false);
    await move(ONE);
    await answerOld(old);
    const between = { body: body(), held: held() };
    await move([[B, A]]);
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect(between).toMatchObject({ body: { missing: { path: B, actions: ACTIONS }, editor: null }, held: { ...KEPT, pageMissing: B } });
    expect({ notes: notes.filter((n) => n.startsWith("Saved")), reads: reads.map((r) => r.path), body: body(), line: saveLine() }).toEqual({
      notes: [said("the tab changed meanwhile")],
      reads: [A],
      body: { missing: { path: A, actions: ACTIONS }, editor: null },
      line: null,
    });
    expect(held()).toMatchObject({ ...KEPT, pageMissing: A });
  });

  test("the read answering 404 before the page has followed the move: Close closes the tab, with its text kept on this device at the path the tab went to", async () => {
    await readEndsBeforeThePageFollows(404);
    expect(body()).toEqual({ missing: { path: B, actions: ACTIONS }, editor: null });

    await press(".missing-actions", "Close");
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect({
      open: readTab(TAB) !== undefined,
      stopped: notes.filter((n) => n.startsWith("Close stopped")),
      left: storedCopies(A).map((c) => c.text),
      kept: storedCopies(B).filter((c) => c.lock).map((c) => c.text),
    }).toEqual({ open: false, stopped: [], left: [], kept: [T] });
  });
});
