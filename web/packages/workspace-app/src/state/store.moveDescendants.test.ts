// @vitest-environment jsdom
//
// What a move of a folder through the page does, at its answer, to the missing state of the tabs under that folder, by either gesture: a single move (`fileOps.moveTo`) and the transfer of many entries (`fileOps.moveManyTo`). Each tab it took along is the case a tab of a moved file is: a tab a pump holds stays missing, named at the path it is now at, with no classic unsaved mark, and a classic tab that holds text is no longer missing and keeps its text unsaved. A tab the move did not take, at a path that only starts with the folder's new name, keeps its missing state as it was. Through the real tab, registry, sync and store modules in a page with Web Locks, with the files route answered by hand.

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
import { blank, goLive, installDocSockets, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import type { TreeEntry } from "../api/types";
import { setSocketFactory } from "../api/transport";
import { setNotifyHandler } from "./notify.svelte";
import { fileOps, reconcileWorkspaceRootAvailability } from "./store.svelte";
import { hubFor, pumpFor, replicaReadingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, markTabFileMissing, setTabContentByPerson, type FileTab } from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "moved-tab";
const OTHER = "other-tab";
const T = "hello!\n";
const MOVED_UNDER_TEXT = "the file the move brought here may hold other text; a save meets it as a conflict";

/// The files on the server, by path; the listings derive their folders.
let files: string[];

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

/// The two gestures that move entries through the page, each as the server answers it.
const GESTURES = {
  "a single move": async (from: string, dir: string) => {
    const to = `${dir}/${from.split("/").at(-1)}`;
    await fileOps.moveTo(from, to);
    return to;
  },
  "a transfer of many entries": async (from: string, dir: string) => {
    await fileOps.moveManyTo([from], dir);
    return `${dir}/${from.split("/").at(-1)}`;
  },
} as const;
type Gesture = keyof typeof GESTURES;
const EACH_GESTURE = Object.keys(GESTURES) as Gesture[];

beforeEach(async () => {
  vi.useFakeTimers();
  localStorage.clear();
  workspace.info = { root: "/w", label: "w" } as never;
  files = ["notes/sub/a.md", "notes/b.md", "archive/keep.md", "archive/notes-old/c.md"];
  setNotifyHandler(() => {});
  installDocSockets();
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "list").mockImplementation(async (dir) => listing(dir));
  vi.spyOn(api, "move").mockImplementation(async (from, to) => {
    moveOnServer(from, to);
    // The server names the item it moved with no intent recorded, which a pumped tab follows as a rename.
    return { renamed: [[from, to]], conflicts: [], rewritten: [], items: [{ from: { root: "workspace", path: from }, to: { root: "workspace", path: to }, intent_id: null }] };
  });
  vi.spyOn(api, "fsTransfer").mockImplementation(async (_op, sources, destDir) => {
    const moved = sources.map((from) => ({ from, to: `${destDir}/${from.split("/").at(-1)}` }));
    for (const { from, to } of moved) moveOnServer(from, to);
    return { moved, skipped: [], conflicts: [], items: moved.map(({ from, to }) => ({ from: { root: "workspace", path: from }, to: { root: "workspace", path: to }, intent_id: null })) };
  });
  // The file browser has listed the root.
  await reconcileWorkspaceRootAvailability();
});

afterEach(async () => {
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

/// What a tab holds of its missing state and its text.
function held(id: string) {
  const t = readTab(id)!;
  return {
    path: t.path,
    content: t.content,
    pageMissing: t.fileMissing === null ? null : t.fileMissing.path,
    classicMark: t.unresolvedLiveSave === true,
    saveError: t.saveError ?? null,
  };
}

/// A classic tab at `path` that holds text and was told its file is gone.
function classicMissing(id: string, path: string): FileTab {
  return fileTab({ id, path, content: "kept", saved: "kept", savedMtime: 7, mode: "source", fileMissing: { path, fragment: null } });
}

describe("a missing tab a pump holds, under a folder a move takes along", () => {
  beforeEach(() => {
  });

  /// The tab live over "hello\n" at `path`, edited to T with the push unanswered, then told by the page that its file is gone.
  async function pumpedMissing(path: string): Promise<void> {
    resetLayout([blank(TAB, path)]);
    await load(TAB, "hello\n");
    await settle();
    goLive();
    await settle();
    expect(setTabContentByPerson(readTab(TAB)!, T)).toBe("applied");
    await settle();
    markTabFileMissing(TAB);
    await settle();
  }

  test.each(EACH_GESTURE)("%s of the folder: the tab stays missing, named at the path it is now at, with no classic unsaved mark", async (gesture) => {
    await pumpedMissing("notes/sub/a.md");
    const before = { hub: hubFor(TAB), pump: pumpFor(TAB), held: held(TAB), pumped: replicaReadingOf(readTab(TAB)!) !== null };

    const to = await GESTURES[gesture]("notes", "archive");
    await settle();

    expect({ to, before: before.held, pumped: before.pumped }).toEqual({
      to: "archive/notes",
      before: { path: "notes/sub/a.md", content: T, pageMissing: "notes/sub/a.md", classicMark: false, saveError: null },
      pumped: true,
    });
    expect(held(TAB)).toEqual({ path: "archive/notes/sub/a.md", content: T, pageMissing: "archive/notes/sub/a.md", classicMark: false, saveError: null });
    expect({ hub: hubFor(TAB) === before.hub, pump: pumpFor(TAB) === before.pump, text: hubFor(TAB)?.text() }).toEqual({ hub: true, pump: true, text: T });
  });

  test.each(EACH_GESTURE)("%s of the file itself: the tab stays missing where it now is, as before", async (gesture) => {
    await pumpedMissing("notes/b.md");

    await GESTURES[gesture]("notes/b.md", "archive");
    await settle();

    expect(held(TAB)).toEqual({ path: "archive/b.md", content: T, pageMissing: "archive/b.md", classicMark: false, saveError: null });
  });
});

describe("a missing classic tab that holds text, under a folder a move takes along", () => {
  test.each(EACH_GESTURE)("%s of the folder: it is no longer missing, and its text, which may be its only copy, is kept unsaved; a tab the move did not take keeps its missing state", async (gesture) => {
    resetLayout([classicMissing(TAB, "notes/sub/a.md"), classicMissing(OTHER, "archive/notes-old/c.md")]);

    await GESTURES[gesture]("notes", "archive");
    await settle();

    expect({ pumped: replicaReadingOf(readTab(TAB)!) !== null, moved: held(TAB), other: held(OTHER) }).toEqual({
      pumped: false,
      moved: { path: "archive/notes/sub/a.md", content: "kept", pageMissing: null, classicMark: true, saveError: MOVED_UNDER_TEXT },
      other: { path: "archive/notes-old/c.md", content: "kept", pageMissing: "archive/notes-old/c.md", classicMark: false, saveError: null },
    });
  });

  test.each(EACH_GESTURE)("%s of the file itself: it is no longer missing and keeps its text unsaved, as before", async (gesture) => {
    resetLayout([classicMissing(TAB, "notes/b.md")]);

    await GESTURES[gesture]("notes/b.md", "archive");
    await settle();

    expect(held(TAB)).toEqual({ path: "archive/b.md", content: "kept", pageMissing: null, classicMark: true, saveError: MOVED_UNDER_TEXT });
  });
});
