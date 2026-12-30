// @vitest-environment jsdom
//
// A tab the page itself holds missing its file (as a lost workspace root marks every open tab), while this page's own move takes its path away. For a pumped tab the server's session says the file is gone before it answers the move, so the pump stops and keeps its text, as for any file that went, and its live banner shows nothing until the move ends. Until then the missing-file state offers neither Save here, which would create a second file at the path the first one is leaving, nor Find, which would look for a file whose place the move already names; its other actions stay. A move that fails leaves the tab at its path with the file still gone, and the state offers both again; a move the page follows takes the tab and its mark along with nothing created, and the state offers both at the path the tab went to. Mounted, through the real editor, store and tab modules in a page with Web Locks, with the move made by the file operations and answered by hand.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";

vi.mock("../state/caretIndex");

import FileEditorTab from "./FileEditorTab.svelte";
import { settleLocks } from "../__tests__/fakeLocks";
import { answer, blank, goLive, installDocSockets, lastDocSocket, load, proveGone, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { installEditorDom } from "../__tests__/wysiwyg";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import type { MoveResponse, TreeEntry } from "../api/types";
import { setNotifyHandler } from "../state/notify.svelte";
import { installRecoveryCopies } from "../state/recoveryCopies.svelte";
import { fileOps, reconcileWorkspaceRootAvailability } from "../state/store.svelte";
import { replicaReadingOf, resetTabDocsForTests } from "../state/tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, forgetFileChecksForTests, markTabFileMissing, setTabContentByPerson } from "../state/tabs.svelte";
import { workspace } from "../state/workspace.svelte";

installEditorDom();

const TAB = "marked-tab";
const FOLDER = "notes/sub";
const A = "notes/sub/a.md";
const MOVED_TO = "archive/sub";
const LANDED = "archive/sub/a.md";
const T = "hello!\n";

/// The files on the server, by path; the listings derive their folders.
let files: string[];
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

beforeEach(async () => {
  vi.useFakeTimers();
  localStorage.clear();
  workspace.info = { root: "/w", label: "w" } as never;
  files = [A, "notes/b.md", "archive/keep.md"];
  setNotifyHandler(() => {});
  installDocSockets();
  stop = installRecoveryCopies();
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "list").mockImplementation(async (dir) => listing(dir));
  vi.spyOn(api, "read").mockImplementation(async (path) => answer(path, "hello\n"));
  vi.spyOn(api, "create").mockResolvedValue(undefined);
  // From here on a load's read of the whole file is never answered.
  vi.spyOn(api, "readStream").mockImplementation(() => new Promise(() => {}));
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

/// The tab live over "hello\n", mounted, edited to T with the push unanswered, then marked missing its file by the page.
async function marked(): Promise<void> {
  resetLayout([blank(TAB, A)]);
  await load(TAB, "hello\n");
  await settle();
  goLive();
  await settle();
  mounted = mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } });
  await settle();
  expect(setTabContentByPerson(readTab(TAB)!, T)).toBe("applied");
  await settle();
  markTabFileMissing(TAB);
  await settle();
}

/// The page moves the folder above the tab's file, and the server's answer waits; then, for a pumped tab (`heard`), the server's session at the path the file left says the file is gone, as it does before the move is answered.
async function heldFolderMove(heard = true) {
  let answerNow: (r: MoveResponse) => void = () => {};
  let failNow: (e: unknown) => void = () => {};
  vi.spyOn(api, "move").mockImplementationOnce(() => new Promise<MoveResponse>((resolve, reject) => {
    answerNow = resolve;
    failNow = reject;
  }));
  const moving = fileOps.moveTo(FOLDER, MOVED_TO);
  await settle();
  if (heard) {
    lastDocSocket().deliver({ type: "removed" });
    await settle();
  }
  return {
    async answer(): Promise<void> {
      files = files.map((p) => (p.startsWith(`${FOLDER}/`) ? `${MOVED_TO}${p.slice(FOLDER.length)}` : p));
      // The server names the item it moved with no intent recorded, which a pumped tab follows as a rename.
      answerNow({ renamed: [[FOLDER, MOVED_TO]], conflicts: [], rewritten: [], items: [{ from: { root: "workspace", path: FOLDER }, to: { root: "workspace", path: MOVED_TO }, intent_id: null }] });
      await moving;
      await settle();
    },
    async fail(): Promise<void> {
      failNow(new ApiError(500, "the disk is full"));
      await moving;
      await settle();
    },
  };
}

/// The missing-file state's actions, each with whether it can be pressed; null where the state is not shown.
function missingActions(): Record<string, boolean> | null {
  if (target.querySelector(".missing-file-state") === null) return null;
  const actions: Record<string, boolean> = {};
  for (const b of target.querySelectorAll<HTMLButtonElement>(".missing-actions button")) actions[b.textContent?.trim() ?? ""] = !b.disabled;
  return actions;
}

/// What the tab holds: where it is, whether its pump heard the file go, the page's own missing mark, and its text.
function held() {
  const t = readTab(TAB)!;
  return { path: t.path, pumpMissing: replicaReadingOf(t)?.missing ?? null, pageMissing: t.fileMissing?.path ?? null, content: t.content };
}

function banner(): string | null {
  return target.querySelector(".recovery-banner-text")?.textContent?.trim() ?? null;
}

const GONE = "This file is no longer on the server. Your text is still in this tab.";
const MOVED = "This file moved on the server. Your text is still in this tab.";
/// The missing-file state's actions while the move takes the tab's path away, and once nothing holds them.
const HELD = { "Save here": false, Find: false, Download: true, Close: true };
const OFFERED = { "Save here": true, Find: true, Download: true, Close: true };

describe("a pumped tab the page holds missing its file, whose pump hears the file go while this page's own move takes its path away", () => {
  test("its missing-file state offers neither Save here nor Find while the move is out, and offers both once the move has failed with the file still gone", async () => {
    await marked();
    const before = missingActions();
    const move = await heldFolderMove();
    const during = { actions: missingActions(), banner: banner(), held: held() };

    // At the move's end the pump's check runs, and finds the file gone.
    await proveGone(TAB, () => move.fail(), settle);

    expect(before).toEqual(OFFERED);
    expect(during).toEqual({ actions: HELD, banner: null, held: { path: A, pumpMissing: false, pageMissing: A, content: T } });
    expect({ actions: missingActions(), banner: banner(), held: held(), creates: vi.mocked(api.create).mock.calls }).toEqual({
      actions: OFFERED, banner: GONE, held: { path: A, pumpMissing: true, pageMissing: A, content: T }, creates: [],
    });
  });

  test("its missing-file state offers neither Save here nor Find while the move is out, and the tab follows the move with nothing created", async () => {
    await marked();
    const move = await heldFolderMove();
    const during = missingActions();

    await move.answer();

    // The page's own mark follows the tab to where the move put it (`clearMovedTabMissing`), where nothing holds its actions any more.
    expect(during).toEqual(HELD);
    expect({ actions: missingActions(), banner: banner(), held: held(), creates: vi.mocked(api.create).mock.calls }).toEqual({
      actions: OFFERED, banner: MOVED, held: { path: LANDED, pumpMissing: false, pageMissing: LANDED, content: T }, creates: [],
    });
  });
});

describe("a classic tab the page holds missing its file, while this page's own move takes its path away", () => {
  test("its missing-file state offers neither Save here nor Find while the move is out, and offers both once the move has failed", async () => {
    resetLayout([fileTab({ id: TAB, path: A, content: T, saved: "hello\n", savedMtime: 7, mode: "source", fileMissing: { path: A, fragment: null } })]);
    mounted = mount(FileEditorTab, { target, props: { tab: readTab(TAB)!, active: true, focused: false } });
    await settle();
    const before = missingActions();
    const move = await heldFolderMove(false);
    const during = missingActions();

    await move.fail();

    // A classic tab's state offers no Download: its text is the tab's own, which Save here writes.
    expect({ before, during, after: missingActions(), creates: vi.mocked(api.create).mock.calls }).toEqual({
      before: { "Save here": true, Find: true, Close: true }, during: { "Save here": false, Find: false, Close: true },
      after: { "Save here": true, Find: true, Close: true }, creates: [],
    });
  });
});
