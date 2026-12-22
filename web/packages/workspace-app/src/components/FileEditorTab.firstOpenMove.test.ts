// @vitest-environment jsdom
//
// A file opened into a new tab whose read is still out when the workspace's root goes missing: the tab is told its file is gone and stops reading as loading. The root comes back and the file is moved, away or away and back, before the old read answers. That read is of the path the file left, so its answer installs nothing, and the editor must then show the text of a fresh read of the file where it now is, or that read's failure: never an empty, editable document for a file nothing read. Mounted, through the real editor, store and tab modules, with every read answered by hand, with live editing on (the default) and off.

import { EditorView } from "@codemirror/view";
import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";

import FileEditorTab from "./FileEditorTab.svelte";
import { answer, installDocSockets, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, resetLayout } from "../__tests__/tabs";
import { installEditorDom } from "../__tests__/wysiwyg";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { fileOps, reconcileWorkspaceRootAvailability } from "../state/store.svelte";
import { clearRecentlyClosedTabsForTest, openFileTabs, openInPane, type FileTab } from "../state/tabs.svelte";
import { workspace } from "../state/workspace.svelte";

installEditorDom();

const PANE = "pane-test";
const A = "notes/a.md";
const B = "notes/b.md";
const FRESH = "the file's text\n";
const OLD_TEXT = "text before the move\n";

/// The reads of whole files the page asks for, each answered by hand.
type Read = { path: string; answer(content: string): void; fail(reason: unknown): void };
let reads: Read[];
/// Where the file is on the server: the listing names it there.
let file: string;
let list: MockInstance<typeof api.list>;
let target: HTMLElement;
let mounted: ReturnType<typeof mount> | null = null;

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  workspace.info = { root: "/w", label: "w" } as never;
  installDocSockets();
  reads = [];
  file = A;
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "readStream").mockImplementation((path) => new Promise((resolve, reject) => {
    reads.push({ path, answer: (content) => resolve(answer(path, content)), fail: reject });
  }));
  vi.spyOn(api, "move").mockImplementation(async (from, to) => {
    file = to;
    return { renamed: [[from, to]], conflicts: [], rewritten: [] };
  });
  list = vi.spyOn(api, "list").mockImplementation(async () => [{ path: file, is_dir: false, size: FRESH.length, mtime: 3 }]);
  resetLayout([]);
  target = document.createElement("div");
  document.body.append(target);
});

afterEach(async () => {
  if (mounted !== null) await unmount(mounted);
  mounted = null;
  document.body.innerHTML = "";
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
  flushSync();
  await turns();
}

/// Opens A into a new tab with its read parked, and mounts the tab's editor. The file browser has listed the root, with the file at A.
async function openMounted(): Promise<{ tab: FileTab; opening: Promise<void> }> {
  await reconcileWorkspaceRootAvailability();
  const opening = openInPane(PANE, A, { mode: "source" });
  await settle();
  const tab = openFileTabs()[0]!;
  expect(tab.loading).toBe(true);
  mounted = mount(FileEditorTab, { target, props: { tab, active: true, focused: false } });
  await settle();
  return { tab, opening };
}

/// The workspace's root goes missing, which the next listing says by its code, and is back at the listing after it.
async function rootGoneAndBack(): Promise<void> {
  list.mockRejectedValueOnce(new ApiError(404, "root gone", { error: "root gone", code: "workspace_root_missing" }));
  await reconcileWorkspaceRootAvailability();
  await settle();
  await reconcileWorkspaceRootAvailability();
  await settle();
}

async function move(tab: FileTab, trip: readonly (readonly [string, string])[]): Promise<void> {
  for (const [from, to] of trip) {
    await fileOps.moveTo(from, to);
    expect({ tab: tab.path, file }).toEqual({ tab: to, file: to });
    await settle();
  }
}

function answerOld(code: number): void {
  if (code === 200) reads[0]!.answer(OLD_TEXT);
  else reads[0]!.fail(new ApiError(code, code === 404 ? "not found" : "late failure"));
}

/// The read a move started for the tab, at the path the tab is now at: never the first open's own.
function freshRead(tab: FileTab): Read {
  const read = reads.at(-1)!;
  expect({ reads: reads.length > 1, path: read.path }).toEqual({ reads: true, path: tab.path });
  return read;
}

/// What the tab's body shows: the editor's text and whether it takes input, or the state shown in its place.
function body(tab: FileTab) {
  const content = target.querySelector<HTMLElement>(".cm-content");
  const view = content === null ? null : EditorView.findFromDOM(content);
  return {
    editor: view === null ? null : view.state.doc.toString(),
    editable: content?.getAttribute("contenteditable") ?? null,
    readingBar: target.querySelector(".loading-toolbar") !== null,
    missing: target.querySelector(".missing-file-state .missing-path")?.textContent ?? null,
    failure: target.querySelector(".error-placeholder")?.textContent ?? null,
    loading: tab.loading,
    text: tab.content,
  };
}

const ONE = [[A, B]] as const;
const BACK = [[A, B], [B, A]] as const;
const SYNC = [["live editing on", null], ["live editing off", "0"]] as const;
const TRIPS = [["one move", ONE], ["a move away and back", BACK]] as const;
const OLD = [200, 404, 500] as const;
const CASES = SYNC.flatMap(([sync, flag]) => TRIPS.flatMap(([name, trip]) => OLD.map((old) => [sync, name, old, flag, trip] as const)));

describe("a file opened while the root went missing, then moved before its read answered", () => {
  test.each(CASES)("%s, %s, the old read answering %i: the editor shows the text read where the file now is", async (_sync, _name, old, flag, trip) => {
    if (flag !== null) localStorage.setItem("chan.docsync", flag);
    const { tab, opening } = await openMounted();
    await rootGoneAndBack();
    expect(body(tab)).toMatchObject({ editor: null, missing: A, loading: false });
    await move(tab, trip);

    // While the fresh read is out the tab mounts no editor, under the bar that says it reads: nothing has installed a text to show.
    const reading = { editor: null, editable: null, readingBar: true, missing: null, failure: null, loading: true, text: "" };
    expect(reads.map((r) => r.path)).toEqual([A, ...trip.map((step) => step[1])]);
    expect(body(tab)).toEqual(reading);
    answerOld(old);
    await opening;
    await settle();
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();
    expect(body(tab)).toEqual(reading);
    freshRead(tab).answer(FRESH);
    await settle();
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect({ reads: reads.length, body: body(tab), saved: tab.saved, missing: tab.fileMissing, error: tab.error }).toEqual({
      reads: trip.length + 1,
      body: { editor: FRESH, editable: "true", readingBar: false, missing: null, failure: null, loading: false, text: FRESH },
      saved: FRESH,
      missing: null,
      error: null,
    });
  });

  test.each(SYNC.flatMap(([sync, flag]) => TRIPS.map(([name, trip]) => [sync, name, flag, trip] as const)))(
    "%s, %s, then a fresh read that fails: the failure shows in place of the editor",
    async (_sync, _name, flag, trip) => {
      if (flag !== null) localStorage.setItem("chan.docsync", flag);
      const { tab, opening } = await openMounted();
      await rootGoneAndBack();
      await move(tab, trip);
      freshRead(tab).fail(new ApiError(500, "disk full"));
      await settle();
      answerOld(200);
      await opening;
      await settle();
      await vi.advanceTimersByTimeAsync(2_000);
      await settle();

      expect({ reads: reads.length, body: body(tab), error: tab.error }).toEqual({
        reads: trip.length + 1,
        body: { editor: null, editable: null, readingBar: false, missing: null, failure: "disk full", loading: false, text: "" },
        error: "disk full",
      });
    },
  );

  test.each(SYNC)("%s, a fresh read that finds no file: the tab shows the file missing at its own path", async (_sync, flag) => {
    if (flag !== null) localStorage.setItem("chan.docsync", flag);
    const { tab, opening } = await openMounted();
    await rootGoneAndBack();
    await move(tab, BACK);
    freshRead(tab).fail(new ApiError(404, "not found"));
    await settle();
    answerOld(200);
    await opening;
    await settle();
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect({ reads: reads.length, body: body(tab) }).toEqual({
      reads: 3,
      body: { editor: null, editable: null, readingBar: false, missing: A, failure: null, loading: false, text: "" },
    });
  });
});

describe("a file opened where there was none, then moved once one came to its path", () => {
  test.each(SYNC)("%s: the tab still shows the file missing, never an empty editor", async (_sync, flag) => {
    if (flag !== null) localStorage.setItem("chan.docsync", flag);
    const { tab, opening } = await openMounted();
    reads[0]!.fail(new ApiError(404, "not found"));
    await opening;
    await settle();
    expect(body(tab)).toMatchObject({ editor: null, missing: A, loading: false });
    await move(tab, ONE);
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();

    expect({ reads: reads.length, body: body(tab) }).toEqual({
      reads: 1,
      body: { editor: null, editable: null, readingBar: false, missing: A, failure: null, loading: false, text: "" },
    });
  });
});

describe("a file opened and moved before its read answered, with the root there throughout", () => {
  test.each(SYNC.flatMap(([sync, flag]) => TRIPS.map(([name, trip]) => [sync, name, flag, trip] as const)))(
    "%s, %s: the editor shows the text read where the file now is",
    async (_sync, _name, flag, trip) => {
      if (flag !== null) localStorage.setItem("chan.docsync", flag);
      const { tab, opening } = await openMounted();
      await move(tab, trip);
      answerOld(200);
      await opening;
      await settle();
      freshRead(tab).answer(FRESH);
      await settle();
      await vi.advanceTimersByTimeAsync(2_000);
      await settle();

      expect({ reads: reads.map((r) => r.path), body: body(tab) }).toEqual({
        reads: [A, ...trip.map((step) => step[1])],
        body: { editor: FRESH, editable: "true", readingBar: false, missing: null, failure: null, loading: false, text: FRESH },
      });
    },
  );
});
