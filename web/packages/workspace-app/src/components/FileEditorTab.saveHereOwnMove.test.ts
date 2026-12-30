// @vitest-environment jsdom
//
// A tab a pump holds, while a move this page asked for takes its path away. chan-server renames the file and has the session at the path it left say the file is gone before it answers the move, so the tab's pump stops and keeps its text as for any file that went. The file is where the move put it: until the page has followed the answer, the tab offers no Save here, which would create a second file at the path the first one left, and a Save here asked for anyway creates nothing. A move the page follows takes the tab along, and the missing-file words and actions never show at the path it left. A move that ends with the tab still at its path (it failed, or it did not take that entry) shows them then, and Save here writes there. The missing-file state the page itself gave a tab offers neither Save here nor Find through the move, keeps its other actions, and offers both again at its end. Mounted, through the real editor, store and tab modules in a page with Web Locks, with the move made by the file operations and answered by hand.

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
import { answer, blank, goLive, installDocSockets, lastDocSocket, load, proveGone, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { installEditorDom } from "../__tests__/wysiwyg";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import type { MoveResponse, TransferResponse, TreeEntry } from "../api/types";
import { setNotifyHandler } from "../state/notify.svelte";
import { installRecoveryCopies } from "../state/recoveryCopies.svelte";
import { fileOps, reconcileWorkspaceRootAvailability } from "../state/store.svelte";
import { pumpFor, replicaReadingOf, resetTabDocsForTests } from "../state/tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  forgetFileChecksForTests,
  markTabFileMissing,
  saveMissingReplicaHere,
  setTabContentByPerson,
} from "../state/tabs.svelte";
import { workspace } from "../state/workspace.svelte";

installEditorDom();

const TAB = "leaving-tab";
const FOLDER = "notes/sub";
const A = "notes/sub/a.md";
const BESIDE = "notes/b.md";
const T = "hello!\n";
const STILL = "Your text is still in this tab.";
const GONE = `This file is no longer on the server. ${STILL}`;
const MOVED = `This file moved on the server. ${STILL}`;
/// What a tab says once its Save here has created the file, until its new pump's first answer.
const CHECKING = `Checking that the file on the server holds this tab's text. ${STILL}`;

/// The files on the server, by path; the listings derive their folders.
let files: string[];
/// The reads of whole files a load asks for, each answered by hand.
let reads: { path: string; answer(content: string): void }[];
let notes: string[];
let target: HTMLElement;
let mounted: ReturnType<typeof mount> | null = null;
let stop: () => void = () => {};

/// The entries the server lists directly under `dir` (the root for none).
function listing(dir: string | null | undefined): TreeEntry[] {
  const prefix = dir ? `${dir}/` : "";
  const children = new Map<string, boolean>();
  for (const path of files) {
    if (!path.startsWith(prefix)) continue;
    const rest = path.slice(prefix.length).split("/");
    children.set(`${prefix}${rest[0]}`, rest.length > 1 || children.get(`${prefix}${rest[0]}`) === true);
  }
  return [...children].map(([path, isDir]) => ({ path, is_dir: isDir, size: 0, mtime: 3 }));
}

/// The server moves `from`, a file or a folder, to `to`.
function moveOnServer(from: string, to: string): void {
  files = files.map((p) => (p === from ? to : p.startsWith(`${from}/`) ? `${to}${p.slice(from.length)}` : p));
}

beforeEach(async () => {
  vi.useFakeTimers();
  localStorage.clear();
  workspace.info = { root: "/w", label: "w" } as never;
  files = [A, BESIDE, "archive/keep.md"];
  reads = [];
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
  stop = installRecoveryCopies();
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "list").mockImplementation(async (dir) => listing(dir));
  // A move's end asks the files route about a tab it left at its path: the file is there.
  vi.spyOn(api, "read").mockImplementation(async (path) => answer(path, "hello\n"));
  vi.spyOn(api, "create").mockResolvedValue(undefined);
  // The file browser has listed the root.
  await reconcileWorkspaceRootAvailability();
  target = document.createElement("div");
  document.body.append(target);
});

afterEach(async () => {
  if (mounted !== null) await unmount(mounted);
  mounted = null;
  document.body.innerHTML = "";
  forgetFileChecksForTests();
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

/// A move the page asked for, held at the server: `moving` ends once the page has dealt with its answer. `landed` is where the tab's file is once the server has made the move.
type HeldMove = { moving: Promise<unknown>; answer(): void; fail(): void; skip(): void; landed: string };

/// The page moves `from` to `to` by a single move, whose answer waits.
function heldMove(from: string, to: string): HeldMove {
  let answerNow: (r: MoveResponse) => void = () => {};
  let failNow: (e: unknown) => void = () => {};
  vi.spyOn(api, "move").mockImplementationOnce(() => new Promise<MoveResponse>((resolve, reject) => {
    answerNow = resolve;
    failNow = reject;
  }));
  const fail = (): void => failNow(new ApiError(500, "the disk is full"));
  return {
    moving: fileOps.moveTo(from, to),
    answer: () => {
      moveOnServer(from, to);
      // The server names the item it moved with no intent recorded, which a pumped tab follows as a rename.
      answerNow({ renamed: [[from, to]], conflicts: [], rewritten: [], items: [{ from: { root: "workspace", path: from }, to: { root: "workspace", path: to }, intent_id: null }] });
    },
    fail,
    skip: fail,
    landed: A === from ? to : `${to}${A.slice(from.length)}`,
  };
}

/// The page moves `sources` into `destDir` by one transfer of many entries, whose answer waits.
function heldTransfer(sources: string[], destDir: string): HeldMove {
  let answerNow: (r: TransferResponse) => void = () => {};
  let failNow: (e: unknown) => void = () => {};
  vi.spyOn(api, "fsTransfer").mockImplementationOnce(() => new Promise<TransferResponse>((resolve, reject) => {
    answerNow = resolve;
    failNow = reject;
  }));
  const landing = (from: string): string => `${destDir}/${from.split("/").at(-1)}`;
  return {
    moving: fileOps.moveManyTo(sources, destDir),
    answer: () => {
      const moved = sources.map((from) => ({ from, to: landing(from) }));
      for (const { from, to } of moved) moveOnServer(from, to);
      // Each item moved with no intent recorded, which a pumped tab follows as a rename.
      answerNow({ moved, skipped: [], conflicts: [], items: moved.map(({ from, to }) => ({ from: { root: "workspace", path: from }, to: { root: "workspace", path: to }, intent_id: null })) });
    },
    fail: () => failNow(new ApiError(500, "the disk is full")),
    // The server moved the entry beside the tab's folder and left that folder where it was.
    skip: () => {
      moveOnServer(BESIDE, landing(BESIDE));
      answerNow({ moved: [{ from: BESIDE, to: landing(BESIDE) }], skipped: [FOLDER], conflicts: [] });
    },
    landed: `${landing(FOLDER)}${A.slice(FOLDER.length)}`,
  };
}

/// The moves that take the tab's path away: of its file, of the folder above it, and of that folder among many entries.
const MOVES = [
  ["a move of the file", () => heldMove(A, "notes/sub/b.md")],
  ["a move of the folder above it", () => heldMove(FOLDER, "archive/sub")],
  ["a transfer of many entries that takes the folder above it", () => heldTransfer([FOLDER, BESIDE], "archive")],
] as const;

/// The same moves, each ending with the tab still at its path: the server failed it, or answered a transfer that left the tab's folder where it was.
const LEFT = [
  ["a move of the file that failed", () => heldMove(A, "notes/sub/b.md"), (m: HeldMove) => m.fail()],
  ["a move of the folder above it that failed", () => heldMove(FOLDER, "archive/sub"), (m: HeldMove) => m.fail()],
  ["a transfer of many entries that failed", () => heldTransfer([FOLDER, BESIDE], "archive"), (m: HeldMove) => m.fail()],
  ["a transfer of many entries that did not take the folder above it", () => heldTransfer([FOLDER, BESIDE], "archive"), (m: HeldMove) => m.skip()],
] as const;

/// From here on every read a load makes waits in `reads` for its answer.
function park(): void {
  reads = [];
  vi.spyOn(api, "readStream").mockImplementation((path) => new Promise((resolve) => {
    reads.push({ path, answer: (content) => resolve(answer(path, content)) });
  }));
}

/// The tab live over "hello\n" and mounted, edited to T with the push unanswered.
async function edited(): Promise<void> {
  resetLayout([blank(TAB, A)]);
  await load(TAB, "hello\n");
  await settle();
  goLive();
  await settle();
  mounted = mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } });
  await settle();
  expect(setTabContentByPerson(readTab(TAB)!, T)).toBe("applied");
  await settle();
  park();
}

/// The server's session at the path the file left says the file is gone, as it does before the move is answered.
async function removed(): Promise<void> {
  lastDocSocket().deliver({ type: "removed" });
  await settle();
}

function buttons(within: string): string[] {
  return [...target.querySelectorAll<HTMLButtonElement>(`${within} button`)].filter((b) => !b.disabled).map((b) => b.textContent?.trim() ?? "");
}

/// Whether anything the tab shows offers Save here.
function offersSaveHere(): boolean {
  return [...buttons(".recovery-banner"), ...buttons(".missing-actions")].includes("Save here");
}

async function press(within: string, label: string): Promise<void> {
  [...target.querySelectorAll<HTMLButtonElement>(`${within} button`)].find((b) => b.textContent?.trim() === label)?.click();
  await settle();
}

/// What the tab shows: its banner's words and actions, the missing-file state's actions, and the editor's text.
function shown() {
  const content = target.querySelector<HTMLElement>(".cm-content");
  return {
    banner: target.querySelector(".recovery-banner-text")?.textContent?.trim() ?? null,
    bannerActions: buttons(".recovery-banner"),
    missingActions: target.querySelector(".missing-file-state") === null ? null : buttons(".missing-actions"),
    editor: content === null ? null : EditorView.findFromDOM(content)?.state.doc.toString() ?? null,
  };
}

/// What the tab holds through the move: its pump stopped over a file that is gone, its text, and its copy on this device, wherever the registry keeps it.
function held() {
  const t = readTab(TAB)!;
  return {
    path: t.path,
    pump: pumpFor(TAB) !== undefined,
    pumpMissing: replicaReadingOf(t)?.missing,
    pageMissing: t.fileMissing?.path ?? null,
    content: t.content,
    copies: [A, "notes/sub/b.md", "archive/sub/a.md"].flatMap((p) => storedCopies(p)).filter((c) => c.lock).map((c) => c.text),
  };
}

const QUIET = { banner: null, bannerActions: [], missingActions: null, editor: T };
const STOPPED = { pump: true, pumpMissing: true, pageMissing: null, content: T, copies: [T] };
/// While the move is out the pump's check of the file waits for its end: nothing says the file is gone, and the text and its copy are kept.
const WAITING = { ...STOPPED, pumpMissing: false };

/// Whether the tab offered Save here in any of the turns `moving` took to end.
async function offeredUntil(moving: Promise<unknown>): Promise<boolean> {
  let ended = false;
  let offered = false;
  void moving.then(() => (ended = true));
  for (let turn = 0; turn < 400 && !ended; turn += 1) {
    await Promise.resolve();
    flushSync();
    offered ||= offersSaveHere();
  }
  expect(ended).toBe(true);
  return offered;
}

describe("a pumped tab whose pump hears the file go while this page's own move takes its path away", () => {
  test.each(MOVES)("%s: no Save here is offered and one asked for creates nothing while the move is out, and the tab follows the move with nothing created", async (_what, start) => {
    await edited();
    const move = start();
    await settle();
    await removed();
    const during = { shown: shown(), held: held() };
    const asked = saveMissingReplicaHere(TAB);
    await settle();
    const creates = [...vi.mocked(api.create).mock.calls];
    const result = await asked;

    move.answer();
    const offered = await offeredUntil(move.moving);
    await settle();

    // Read once the move has ended, so no move is left out for the next test.
    expect(during).toEqual({ shown: QUIET, held: { ...WAITING, path: A } });
    expect({ creates, result }).toEqual({ creates: [], result: { kind: "refused", why: "moving" } });
    expect({ offered, creates: vi.mocked(api.create).mock.calls, loads: reads.length, shown: shown(), held: held() }).toEqual({
      offered: false,
      creates: [],
      loads: 0,
      shown: { banner: MOVED, bannerActions: ["Reload", "Save a copy", "Download"], missingActions: null, editor: T },
      held: { ...WAITING, path: move.landed },
    });
  });

  test.each(LEFT)("%s: no Save here is offered while the move is out; at its end the tab says its file is gone, and Save here creates it at the tab's path", async (_what, start, end) => {
    await edited();
    const move = start();
    await settle();
    await removed();
    const during = { shown: shown(), held: held() };

    // At the move's end the pump's check runs, and finds the file gone.
    await proveGone(TAB, async () => {
      end(move);
      await move.moving;
    }, settle);
    await settle();
    const after = { shown: shown(), held: held(), creates: [...vi.mocked(api.create).mock.calls] };

    await press(".recovery-banner", "Save here");
    const created = [...vi.mocked(api.create).mock.calls];
    reads.at(-1)?.answer(T);
    await settle();
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect(during).toEqual({ shown: QUIET, held: { ...WAITING, path: A } });
    expect(after).toEqual({
      shown: { banner: GONE, bannerActions: ["Save here", "Find", "Save a copy", "Download", "Close"], missingActions: null, editor: T },
      held: { ...STOPPED, path: A },
      creates: [],
    });
    expect({ created, reads: reads.map((r) => r.path), saved: notes.filter((n) => n.startsWith("Saved")), banner: shown().banner, editor: shown().editor })
      .toEqual({ created: [[A, false, T]], reads: [A], saved: [`Saved a.md to ${A}.`], banner: CHECKING, editor: T });
  });
});

describe("a tab the page itself holds missing its file, while this page's own move takes its path away", () => {
  /// The tab as each kind of writer holds it, mounted, the page then told its file is gone.
  const KINDS = [
    ["a pumped tab", async () => {
      await edited();
      markTabFileMissing(TAB);
    }],
    ["a classic tab", async () => {
      resetLayout([fileTab({ id: TAB, path: A, content: T, saved: "hello\n", savedMtime: 7, mode: "source", fileMissing: { path: A, fragment: null } })]);
      mounted = mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } });
    }],
  ] as const;

  test.each(KINDS)("%s: its missing-file state offers neither Save here nor Find while the move is out, and offers both again once the move has failed", async (_kind, open) => {
    await open();
    await settle();
    const before = buttons(".missing-actions");
    const move = heldMove(FOLDER, "archive/sub");
    await settle();
    const during = buttons(".missing-actions");
    await press(".missing-actions", "Save here");
    const creates = [...vi.mocked(api.create).mock.calls];

    move.fail();
    await move.moving;
    await settle();

    expect({ before: before.includes("Save here") && before.includes("Find"), during, creates, after: buttons(".missing-actions") })
      .toEqual({ before: true, during: before.filter((label) => label !== "Save here" && label !== "Find"), creates: [], after: before });
  });
});
