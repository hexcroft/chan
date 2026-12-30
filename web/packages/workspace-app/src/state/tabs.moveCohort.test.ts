// @vitest-environment jsdom
//
// A move this page asks for, of a file or a folder, by rename or by transfer, acts on the tabs open at or under its sources in the turn its request goes out, and on no other. Each of those follows the answer's mapping while it still stands as it was then, a load that was reading included, whatever it installed meanwhile; a tab opened after the send, one reloaded since and one opened again under the same id stay where they are, and a tab at the move's target keeps what it had. A load the move cut short is read again where the move took its tab, or at the path it was left at once no move of the page's takes that path away, and never as another move's answer names it. Each moved tab's caret moves under its own key alone, a write still debounced included, and a caret no open tab holds stays at its path. Through the real tab, store and caret modules, with every request answered by hand.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads: the pumped tab below needs one.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

import { ChangeSet } from "@codemirror/state";
import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { FakeLockManager, settleLocks } from "../__tests__/fakeLocks";

import "./docSyncReplica.svelte";
import { closePages, openPage, plantReplica, settle as settlePage, type Page } from "../__tests__/recoveryHarness";
import { installRecovery } from "../__tests__/recoveryStorage";
import { L1 } from "../__tests__/replicaPump";
import { answer, installDocSockets, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { draftPath } from "../__tests__/drafts";
import { api } from "../api/client";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import type { FileResponse, MoveResponse, TransferResponse } from "../api/types";
import { readCaret, recordCaret } from "./caretIndex";
import { applyLocalTransaction, loadReplica, serializeForRecovery } from "./replica/replica";
import type { ReplicaCopy } from "./replica/wire";
import { setNotifyHandler } from "./notify.svelte";
import { fileOps, onWatchEvent, reconcileWorkspaceRootAvailability } from "./store.svelte";
import { pumpBindingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  cancelMissingFileCheck,
  checkFileAfterRefusedAttach,
  clearRecentlyClosedTabsForTest,
  closeTab,
  draftCloseState,
  forgetFileChecksForTests,
  holdsUncheckedFileText,
  layout,
  markTabFileMissing,
  openFileTabs,
  openInPane,
  registerPendingEditFlush,
  rekeyTabsForRename,
  reloadTabFromDisk,
  resolveDraftClose,
  saveMissingTabHere,
  saveTab,
  scheduleMissingFileCheck,
  setTabCaret,
  setTabContentByPerson,
  setTabDocState,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const PANE = "pane-test";
/// A draft's path, as a workspace window holds it.
const DRAFT = draftPath("untitled-9");

/// A request the page sent, answered by hand.
type Held<R> = { from: string; to: string; answer(response: R): void; fail(reason: unknown): void };
/// The reads of whole files the page asks for, each answered by hand.
type Read = { path: string; answer(content: string, extra?: Partial<FileResponse>): void; fail(reason: unknown): void };

let moves: Held<MoveResponse>[];
let transfers: Held<TransferResponse>[];
let reads: Read[];
/// Every read of the files route a check asks, by path.
let checked: string[];
/// The text at each path the files route reads, where a file is there.
let files: Map<string, string>;
/// Ends a listing held back by `holdListing`.
let finishListing: () => void;
let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  // The tabs here are classic, in a page opted out of live sync, but for the pumped one.
  localStorage.setItem("chan.docsync", "0");
  workspace.info = { root: "/w", label: "w" } as never;
  moves = [];
  transfers = [];
  reads = [];
  checked = [];
  files = new Map();
  finishListing = () => {};
  setNotifyHandler(() => {});
  installDocSockets();
  stop = installRecovery();
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "list").mockResolvedValue([]);
  vi.spyOn(api, "move").mockImplementation((from, to) => new Promise((resolve, reject) => {
    moves.push({ from, to, answer: resolve, fail: reject });
  }));
  vi.spyOn(api, "fsTransfer").mockImplementation((_op, sources, destDir) => new Promise((resolve, reject) => {
    transfers.push({ from: sources.join(","), to: destDir, answer: resolve, fail: reject });
  }));
  vi.spyOn(api, "readStream").mockImplementation((path) => new Promise((resolve, reject) => {
    reads.push({ path, answer: (content, extra = {}) => resolve(classic(path, content, extra)), fail: reject });
  }));
  vi.spyOn(api, "read").mockImplementation(async (path) => {
    checked.push(path);
    const text = files.get(path);
    if (text === undefined) throw notFound(path);
    return classic(path, text);
  });
  resetLayout([]);
});

afterEach(async () => {
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
  setNotifyHandler(() => {});
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns(40);
  await settleLocks(10);
  flushSync();
  await turns(40);
}

const notFound = (path: string) => new ApiError(404, `not found: ${path}`);

/// A read of `content` at `path` as the files route answers it, with no document session's version.
function classic(path: string, content: string, extra: Partial<FileResponse> = {}): FileResponse {
  return { path, content, mtime: 2, mtime_ns: "2000000000", writable: true, ...extra } as FileResponse;
}

function renamed(from: string, to: string): MoveResponse {
  return { renamed: [[from, to]], rewritten: [], conflicts: [] };
}

/// The next listing the page asks for, the one a move makes once the server has answered it, is answered only at `finishListing`.
function holdListing(): void {
  vi.mocked(api.list).mockImplementationOnce(() => new Promise((resolve) => {
    finishListing = () => resolve([]);
  }));
}

/// The file browser moves `from` to `to`: the request is out once this returns.
async function sendMove(from: string, to: string): Promise<{ done: Promise<void>; request: Held<MoveResponse> }> {
  const done = fileOps.moveTo(from, to);
  await settle();
  const request = moves.at(-1);
  expect(request && [request.from, request.to], "fixture: the move is sent").toEqual([from, to]);
  return { done, request: request! };
}

/// The file browser moves `sources` into `destDir` by transfer: the request is out once this returns.
async function sendTransfer(sources: string[], destDir: string): Promise<{ done: Promise<string[]>; request: Held<TransferResponse> }> {
  const done = fileOps.moveManyTo(sources, destDir);
  await settle();
  const request = transfers.at(-1);
  expect(request && [request.from, request.to], "fixture: the transfer is sent").toEqual([sources.join(","), destDir]);
  return { done, request: request! };
}

/// Opens `path` in a new tab of the pane, its read parked: the id of the tab.
async function open(path: string): Promise<string> {
  const before = new Set(openFileTabs().map((t) => t.id));
  void openInPane(PANE, path, { mode: "source" });
  await settle();
  const opened = openFileTabs().find((t) => !before.has(t.id) && t.path === path);
  if (opened === undefined) expect.fail(`no tab opened at ${path}`);
  return opened.id;
}

/// Puts a tab that holds `text` at `path` into the pane, as one opened and read earlier.
function place(id: string, path: string, text = "hello\n", over: Partial<FileTab> = {}): void {
  const pane = layout.nodes[PANE] as LeafNode | undefined;
  const tab = fileTab({ id, path, content: text, saved: text, savedMtimeNs: "1000000000", mode: "source", ...over });
  if (pane === undefined) resetLayout([tab]);
  else pane.tabs.push(tab);
}

function shown(id: string) {
  const t = readTab(id);
  if (t === undefined) return null;
  return { path: t.path, text: t.content, loading: t.loading, missing: t.fileMissing !== null };
}

const asked = () => reads.map((r) => r.path);

/// The next read of the files route a check asks, answered only by hand.
function holdCheck(): { found(): void; fail(reason: unknown): void } {
  const held = { found: () => {}, fail: (_reason: unknown) => {} };
  vi.mocked(api.read).mockImplementationOnce((path) => new Promise((resolve, reject) => {
    checked.push(path);
    held.found = () => resolve(classic(path, files.get(path) ?? "hello\n"));
    held.fail = reject;
  }));
  return held;
}

/// A move of the tab's folder that gets no answer it can read: its end asks the files route about the tab it left at its path.
async function moveWithNoAnswer(): Promise<void> {
  const { done, request } = await sendMove("notes", "archive");
  request.fail(new ApiError(500, "uncertain"));
  await done.catch(() => {});
  await settle();
}

/// Lets every wait before a check asks again run out.
async function longAfter(): Promise<void> {
  await vi.advanceTimersByTimeAsync(60_000);
  await settle();
}

describe("a move's answer moves the tabs the move captured as it was sent, and no other", () => {
  const SENDS = [
    ["a rename of the folder", async () => {
      const { done, request } = await sendMove("notes", "archive");
      return async () => {
        request.answer({ renamed: [["notes/a.md", "archive/a.md"], ["notes/b.md", "archive/b.md"]], rewritten: [], conflicts: [] });
        await done;
      };
    }],
    ["a transfer of the folder", async () => {
      const { done, request } = await sendTransfer(["notes"], "archive");
      return async () => {
        request.answer({ moved: [{ from: "notes", to: "archive/notes" }], skipped: [], conflicts: [] });
        await done;
      };
    }],
  ] as const;

  test.each(SENDS)("%s: a tab opened under it after the send and one opened again there under a captured tab's id stay where they are", async (what, send) => {
    place("a", "notes/a.md");
    place("b", "notes/b.md");
    const answered = await send();
    place("c", "notes/c.md");
    await closeTab(PANE, "b");
    place("b", "notes/b.md", "other\n");
    await answered();
    await settle();

    const landed = what === "a rename of the folder" ? "archive/a.md" : "archive/notes/a.md";
    expect({ a: shown("a"), b: shown("b"), c: shown("c") }).toEqual({
      a: { path: landed, text: "hello\n", loading: false, missing: false },
      b: { path: "notes/b.md", text: "other\n", loading: false, missing: false },
      c: { path: "notes/c.md", text: "hello\n", loading: false, missing: false },
    });
  });

  test("a tab the move captured that was reloaded after the send stays at its path, missing the file its own read did not find there", async () => {
    place("a", "notes/a.md");
    const { done, request } = await sendMove("notes/a.md", "notes/b.md");
    void reloadTabFromDisk("a");
    await settle();
    reads[0]!.fail(notFound("notes/a.md"));
    await settle();
    const during = shown("a");
    request.answer(renamed("notes/a.md", "notes/b.md"));
    await done;
    await settle();

    expect({ during, after: shown("a"), asked: asked() }).toEqual({
      during: { path: "notes/a.md", text: "hello\n", loading: false, missing: true },
      after: { path: "notes/a.md", text: "hello\n", loading: false, missing: true },
      asked: ["notes/a.md"],
    });
  });

  test("a tab at the move's target, missing its file, keeps its missing state and its caret: the moved tab's caret is dropped rather than written over it", async () => {
    place("a", "notes/a.md");
    place("t", "notes/b.md", "mine\n", { saved: "", savedMtimeNs: null, savedMtime: null, fileMissing: { path: "notes/b.md", fragment: null } });
    setTabCaret(readTab("a")!, 3, 3);
    setTabCaret(readTab("t")!, 9, 9);
    await vi.advanceTimersByTimeAsync(400);
    const { done, request } = await sendMove("notes/a.md", "notes/b.md");
    request.answer(renamed("notes/a.md", "notes/b.md"));
    await done;
    await settle();
    await vi.advanceTimersByTimeAsync(400);

    expect({
      a: readTab("a")!.path, target: { path: readTab("t")!.path, missing: readTab("t")!.fileMissing !== null },
      carets: { from: readCaret("notes/a.md"), to: readCaret("notes/b.md") },
    }).toEqual({
      a: "notes/b.md", target: { path: "notes/b.md", missing: true },
      carets: { from: null, to: { from: 9, to: 9 } },
    });
  });
});

describe("a moved tab's caret moves under its own key alone", () => {
  test("a moved folder: each tab's caret goes with it, one still waiting to be written lands at the new path and not back at the old one, and a caret no open tab holds stays at its path", async () => {
    place("a", "notes/a.md");
    place("b", "notes/sub/b.md");
    recordCaret("notes/old.md", 5, 5);
    setTabCaret(readTab("b")!, 2, 2);
    await vi.advanceTimersByTimeAsync(400);
    setTabCaret(readTab("a")!, 7, 7);
    const { done, request } = await sendMove("notes", "archive");
    request.answer({ renamed: [["notes/a.md", "archive/a.md"], ["notes/sub/b.md", "archive/sub/b.md"]], rewritten: [], conflicts: [] });
    await done;
    await settle();
    await vi.advanceTimersByTimeAsync(400);

    expect({
      moved: [readCaret("archive/a.md"), readCaret("archive/sub/b.md"), readCaret("archive/old.md")],
      left: [readCaret("notes/a.md"), readCaret("notes/sub/b.md"), readCaret("notes/old.md")],
    }).toEqual({
      moved: [{ from: 7, to: 7 }, { from: 2, to: 2 }, null],
      left: [null, null, { from: 5, to: 5 }],
    });
  });
});

describe("a load reading as the move is sent", () => {
  test("a first open that installs a pump while the answer waits follows the move with it, and a tab opened at the old path after the send stays there", async () => {
    localStorage.removeItem("chan.docsync");
    const id = await open("notes/a.md");
    const { done, request } = await sendMove("notes/a.md", "notes/b.md");
    place("later", "notes/a.md");
    reads[0]!.answer("hello\n", answer("notes/a.md", "hello\n"));
    await settle();
    const installed = pumpBindingOf(readTab(id)!) !== null;
    // The item moved with no intent recorded, which a pumped tab follows as a rename.
    const item = { from: { root: "workspace", path: "notes/a.md" }, to: { root: "workspace", path: "notes/b.md" }, intent_id: null };
    request.answer({ ...renamed("notes/a.md", "notes/b.md"), items: [item] } as MoveResponse);
    await done;
    await settle();

    expect({ installed, moved: shown(id), later: shown("later"), asked: asked() }).toEqual({
      installed: true,
      moved: { path: "notes/b.md", text: "hello\n", loading: false, missing: false },
      later: { path: "notes/a.md", text: "hello\n", loading: false, missing: false },
      asked: ["notes/a.md"],
    });
  });
});

describe("a first open the move cut short, whose answer was lost", () => {
  test("is read again at its path once the move has ended, and shows the file put back there, never read at the target", async () => {
    const id = await open("notes/a.md");
    const { done, request } = await sendMove("notes/a.md", "notes/b.md");
    reads[0]!.fail(notFound("notes/a.md"));
    await settle();
    const during = { shown: shown(id), asked: asked() };
    files.set("notes/a.md", "put back\n");
    request.fail(new UncertainOutcomeError("POST", "/api/move", 10_000));
    await done;
    await settle();
    reads[1]?.answer("put back\n");
    await settle();

    expect({ during, asked: asked(), after: shown(id) }).toEqual({
      during: { shown: { path: "notes/a.md", text: "", loading: false, missing: false }, asked: ["notes/a.md"] },
      asked: ["notes/a.md", "notes/a.md"],
      after: { path: "notes/a.md", text: "put back\n", loading: false, missing: false },
    });
  });

  // A guard: a tab typed into after the cut holds a buffer, which a load would read over.
  test("a tab typed into meanwhile keeps its text and loads nothing; its file is asked about at the files route (control)", async () => {
    const id = await open("notes/a.md");
    const { done, request } = await sendMove("notes/a.md", "notes/b.md");
    reads[0]!.fail(notFound("notes/a.md"));
    await settle();
    setTabContentByPerson(readTab(id)!, "typed\n");
    files.set("notes/a.md", "put back\n");
    request.fail(new UncertainOutcomeError("POST", "/api/move", 10_000));
    await done;
    await settle();

    expect({ asked: asked(), checked, after: shown(id) }).toEqual({
      asked: ["notes/a.md"], checked: ["notes/a.md"],
      after: { path: "notes/a.md", text: "typed\n", loading: false, missing: false },
    });
  });
});

describe("two moves out at once over a first open they cut short: a folder's and the file's", () => {
  // The folder's request is refused while the file's is out: the file's answer alone moves the tab, and the cut load is read once, where it took the tab.
  test.each([
    ["the folder's refusal comes first", false],
    ["the file's answer comes first, its listing held until the folder's refusal", true],
  ] as const)("%s: the refusal starts no load, and the file's answer reads the tab where it took it, once", async (_what, fileFirst) => {
    const id = await open("dir/a.md");
    const folder = await sendMove("dir", "kept");
    const file = await sendMove("dir/a.md", "a.md");
    reads[0]!.fail(notFound("dir/a.md"));
    await settle();
    if (fileFirst) {
      holdListing();
      file.request.answer(renamed("dir/a.md", "a.md"));
      await settle();
    }
    folder.request.fail(new ApiError(409, "destination exists: kept"));
    await folder.done;
    await settle();
    const afterRefusal = asked();
    if (fileFirst) finishListing();
    else file.request.answer(renamed("dir/a.md", "a.md"));
    await file.done;
    await settle();
    reads[1]?.answer("hello\n");
    await settle();

    expect({ afterRefusal, asked: asked(), after: shown(id) }).toEqual({
      afterRefusal: ["dir/a.md"],
      asked: ["dir/a.md", "a.md"],
      after: { path: "a.md", text: "hello\n", loading: false, missing: false },
    });
  });

  test("a folder move sent before the tab opened, which captured none of it: the file move's refusal leaves the cut load until the folder's move ends, which takes nothing from that answer and reads the tab at its path once", async () => {
    const folder = await sendMove("dir", "kept");
    const id = await open("dir/a.md");
    const file = await sendMove("dir/a.md", "a.md");
    reads[0]!.fail(notFound("dir/a.md"));
    await settle();
    file.request.fail(new ApiError(409, "destination exists: a.md"));
    await file.done;
    await settle();
    const afterRefusal = { asked: asked(), shown: shown(id) };
    folder.request.answer(renamed("dir", "kept"));
    await folder.done;
    await settle();
    reads[1]?.fail(notFound("dir/a.md"));
    await settle();

    expect({ afterRefusal, asked: asked(), after: shown(id) }).toEqual({
      afterRefusal: { asked: ["dir/a.md"], shown: { path: "dir/a.md", text: "", loading: false, missing: false } },
      asked: ["dir/a.md", "dir/a.md"],
      after: { path: "dir/a.md", text: "", loading: false, missing: true },
    });
  });
});

describe("the files route's answer to a move's end that asked whether a tab's file is there, heard once the tab is another", () => {
  const A = "notes/a.md";

  afterEach(() => {
    forgetFileChecksForTests();
  });

  test("a Reload that installed the file's text while the read was out: its 404 marks nothing, and nothing is asked again", async () => {
    place("a", A);
    const read = holdCheck();
    await moveWithNoAnswer();
    expect(checked, "fixture: the move's end asked the files route").toEqual([A]);
    const reload = reloadTabFromDisk("a");
    await settle();
    reads[0]!.answer("fresh\n");
    await reload;
    await settle();
    read.fail(notFound(A));
    await settle();
    await longAfter();

    expect({ shown: shown("a"), checked, unchecked: holdsUncheckedFileText(readTab("a")!) }).toEqual({
      shown: { path: A, text: "fresh\n", loading: false, missing: false },
      checked: [A],
      unchecked: false,
    });
  });

  test("a Reload that bound a pump while the read was out: its 404 marks nothing, and the pump keeps the text it loaded", async () => {
    place("a", A);
    const read = holdCheck();
    await moveWithNoAnswer();
    localStorage.removeItem("chan.docsync");
    const reload = reloadTabFromDisk("a");
    await settle();
    reads[0]!.answer("fresh\n", answer(A, "fresh\n"));
    await reload;
    await settle();
    expect(pumpBindingOf(readTab("a")!), "fixture: the Reload bound a pump").not.toBeNull();
    read.fail(notFound(A));
    await settle();
    await longAfter();

    expect({ shown: shown("a"), checked }).toEqual({
      shown: { path: A, text: "fresh\n", loading: false, missing: false },
      checked: [A],
    });
  });

  test("the tab closed and opened again under its id while the read was out: its 404 marks nothing on the tab opened again", async () => {
    place("a", A);
    const read = holdCheck();
    await moveWithNoAnswer();
    await closeTab(PANE, "a", { force: true });
    place("a", A, "other\n");
    await settle();
    read.fail(notFound(A));
    await settle();
    await longAfter();

    expect({ shown: shown("a"), checked }).toEqual({
      shown: { path: A, text: "other\n", loading: false, missing: false },
      checked: [A],
    });
  });

  test("the tab closed and opened again under its id while the read was out: a read that said nothing leaves the tab opened again unchecked by it, and asks nothing again", async () => {
    place("a", A);
    const read = holdCheck();
    await moveWithNoAnswer();
    await closeTab(PANE, "a", { force: true });
    place("a", A, "other\n");
    await settle();
    read.fail(new ApiError(500, "disk on fire"));
    await settle();
    const unchecked = holdsUncheckedFileText(readTab("a")!);
    await longAfter();

    expect({ unchecked, shown: shown("a"), checked }).toEqual({
      unchecked: false,
      shown: { path: A, text: "other\n", loading: false, missing: false },
      checked: [A],
    });
  });

  test("a read that said nothing, then a Reload that installed the file's text before the check asked again: nothing more is asked, and the tab keeps that text", async () => {
    place("a", A);
    const read = holdCheck();
    await moveWithNoAnswer();
    read.fail(new ApiError(500, "disk on fire"));
    await settle();
    const reload = reloadTabFromDisk("a");
    await settle();
    reads[0]!.answer("fresh\n");
    await reload;
    await settle();
    await longAfter();

    expect({ shown: shown("a"), checked, unchecked: holdsUncheckedFileText(readTab("a")!) }).toEqual({
      shown: { path: A, text: "fresh\n", loading: false, missing: false },
      checked: [A],
      unchecked: false,
    });
  });

  test("a 404 heard while a Reload still reads marks nothing; the Reload's failure has the file asked again, and that answer marks it missing with its text kept", async () => {
    place("a", A);
    const read = holdCheck();
    await moveWithNoAnswer();
    const reload = reloadTabFromDisk("a");
    await settle();
    read.fail(notFound(A));
    await settle();
    const during = shown("a");
    reads[0]!.fail(new ApiError(500, "disk on fire"));
    await reload;
    await settle();
    await longAfter();

    expect({ during, after: shown("a"), checked }).toEqual({
      during: { path: A, text: "hello\n", loading: true, missing: false },
      after: { path: A, text: "hello\n", loading: false, missing: true },
      checked: [A, A],
    });
  });

  test("the watcher's word that the file is back while the read was out: its 404 marks nothing", async () => {
    place("a", A);
    const read = holdCheck();
    await moveWithNoAnswer();
    cancelMissingFileCheck("a");
    read.fail(notFound(A));
    await settle();
    await longAfter();

    expect({ shown: shown("a"), checked, unchecked: holdsUncheckedFileText(readTab("a")!) }).toEqual({
      shown: { path: A, text: "hello\n", loading: false, missing: false },
      checked: [A],
      unchecked: false,
    });
  });

  test("a later move's end asks again while the first check waits to ask again: the file is asked once more, not twice", async () => {
    place("a", A);
    files.set(A, "hello\n");
    const first = holdCheck();
    await moveWithNoAnswer();
    first.fail(new ApiError(500, "disk on fire"));
    await settle();
    const second = holdCheck();
    await moveWithNoAnswer();
    await vi.advanceTimersByTimeAsync(5_000);
    await settle();
    const asked = [...checked];
    second.found();
    await settle();
    await longAfter();

    expect({ asked, checked, shown: shown("a"), unchecked: holdsUncheckedFileText(readTab("a")!) }).toEqual({
      asked: [A, A],
      checked: [A, A],
      shown: { path: A, text: "hello\n", loading: false, missing: false },
      unchecked: false,
    });
  });
});

describe("the watcher's check of whether a tab's file is there, heard once a later word or check of the tab has taken over", () => {
  const A = "notes/a.md";
  const B = "notes/b.md";

  afterEach(() => {
    forgetFileChecksForTests();
  });

  /// Puts a tab at `A` whose buffer holds text its file was not saved with.
  function placeTyped(): void {
    place("a", A, "hello\n", { content: "typed\n" });
  }

  /// The watcher says the file at `path` was removed, and the wait before its check reads runs out.
  async function removedHeard(path: string): Promise<void> {
    scheduleMissingFileCheck("a", path);
    await vi.advanceTimersByTimeAsync(150);
    await settle();
  }

  const unchecked = () => holdsUncheckedFileText(readTab("a")!);
  /// The names the page looked up elsewhere in the workspace for a tab whose file it found gone.
  const searched = () => vi.mocked(api.search).mock.calls.map(([name]) => name);

  test("a tab holding unsaved text, its file said to be back while the read was out: the read's 404 marks nothing, and nothing is asked again", async () => {
    placeTyped();
    const read = holdCheck();
    await removedHeard(A);
    expect(checked, "fixture: the watcher's check read the files route").toEqual([A]);
    cancelMissingFileCheck("a");
    read.fail(notFound(A));
    await settle();
    await longAfter();

    expect({ shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
      shown: { path: A, text: "typed\n", loading: false, missing: false },
      checked: [A],
      unchecked: false,
    });
  });

  test("a tab holding unsaved text, its file said to be back while the read was out: a read that said nothing asks nothing again", async () => {
    placeTyped();
    const read = holdCheck();
    await removedHeard(A);
    cancelMissingFileCheck("a");
    read.fail(new ApiError(500, "disk on fire"));
    await settle();
    const after = unchecked();
    await longAfter();

    expect({ after, shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
      after: false,
      shown: { path: A, text: "typed\n", loading: false, missing: false },
      checked: [A],
      unchecked: false,
    });
  });

  test("a tab holding unsaved text that a later check marked missing: the earlier read's 200, heard after it, clears nothing", async () => {
    placeTyped();
    const first = holdCheck();
    await removedHeard(A);
    cancelMissingFileCheck("a");
    await removedHeard(A);
    const marked = shown("a");
    first.found();
    await settle();
    await longAfter();

    expect({ marked, after: shown("a"), checked, unchecked: unchecked() }).toEqual({
      marked: { path: A, text: "typed\n", loading: false, missing: true },
      after: { path: A, text: "typed\n", loading: false, missing: true },
      checked: [A, A],
      unchecked: false,
    });
  });

  test("a tab renamed while the watcher's read of its old path was out, whose new path the watcher then said was removed: that read's answer leaves the tab unchecked until the new path's own check answers", async () => {
    placeTyped();
    const read = holdCheck();
    await removedHeard(A);
    rekeyTabsForRename(A, B);
    scheduleMissingFileCheck("a", B);
    read.fail(notFound(A));
    await settle();
    const during = unchecked();
    await vi.advanceTimersByTimeAsync(150);
    await settle();
    await longAfter();

    expect({ during, shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
      during: true,
      shown: { path: B, text: "typed\n", loading: false, missing: true },
      checked: [A, B],
      unchecked: false,
    });
  });

  test("a tab renamed while its move's end asked about its old path, whose new path the watcher then said was removed: that answer leaves the tab unchecked until the new path's own check answers", async () => {
    placeTyped();
    files.set(B, "hello\n");
    const read = holdCheck();
    await moveWithNoAnswer();
    expect(checked, "fixture: the move's end asked the files route").toEqual([A]);
    rekeyTabsForRename(A, B);
    scheduleMissingFileCheck("a", B);
    read.fail(notFound(A));
    await settle();
    const during = unchecked();
    await vi.advanceTimersByTimeAsync(150);
    await settle();
    await longAfter();

    expect({ during, shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
      during: true,
      shown: { path: B, text: "typed\n", loading: false, missing: false },
      checked: [A, B],
      unchecked: false,
    });
  });

  test("a tab with no unsaved text, its file said to be back while the watcher's reload of it read: the reload's 404 marks nothing and looks nothing up, and nothing is asked again", async () => {
    place("a", A);
    await removedHeard(A);
    expect(asked(), "fixture: the watcher's check reloads the tab").toEqual([A]);
    cancelMissingFileCheck("a");
    reads[0]!.fail(notFound(A));
    await settle();
    await longAfter();

    expect({ shown: shown("a"), asked: asked(), searched: searched(), unchecked: unchecked() }).toEqual({
      shown: { path: A, text: "hello\n", loading: false, missing: false },
      asked: [A],
      searched: [],
      unchecked: false,
    });
  });

  test("a tab with no unsaved text, its file said to be back while the watcher's reload of it read: a reload that said nothing of the file asks nothing again", async () => {
    place("a", A);
    await removedHeard(A);
    cancelMissingFileCheck("a");
    reads[0]!.fail(new ApiError(500, "disk on fire"));
    await settle();
    const after = unchecked();
    await longAfter();

    expect({ after, shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
      after: false,
      shown: { path: A, text: "hello\n", loading: false, missing: false },
      asked: [A],
      unchecked: false,
    });
  });

  test("a tab renamed while its move's end waited to ask again about its old path, whose new path the watcher then said was removed: that wait's end leaves the tab unchecked until the new path's own check answers", async () => {
    place("a", A);
    const first = holdCheck();
    await moveWithNoAnswer();
    expect(checked, "fixture: the move's end asked the files route").toEqual([A]);
    first.fail(new ApiError(500, "disk on fire"));
    await settle();
    const reload = reloadTabFromDisk("a");
    await settle();
    // A second move's end asks while the Reload reads: its check waits to ask again, of the path the tab is at then.
    await moveWithNoAnswer();
    reads[0]!.answer("hello\n");
    await reload;
    await settle();
    rekeyTabsForRename(A, B);
    await vi.advanceTimersByTimeAsync(900);
    await settle();
    expect({ unchecked: unchecked(), asked: asked() }, "fixture: the check still waits, and the rename read nothing").toEqual({ unchecked: true, asked: [A] });
    scheduleMissingFileCheck("a", B);
    await vi.advanceTimersByTimeAsync(100);
    await settle();
    const during = unchecked();
    await vi.advanceTimersByTimeAsync(50);
    await settle();
    reads[1]!.answer("hello\n");
    await settle();
    await longAfter();

    expect({ during, shown: shown("a"), asked: asked(), checked, unchecked: unchecked() }).toEqual({
      during: true,
      shown: { path: B, text: "hello\n", loading: false, missing: false },
      asked: [A, B],
      checked: [A],
      unchecked: false,
    });
  });

  test("a tab with no unsaved text whose watcher's reload finds no file is marked missing, and the one file of its name found elsewhere is offered in its place (control)", async () => {
    vi.mocked(api.search).mockResolvedValue([{ path: "archive/a.md", is_dir: false, mtime: null, size: 0 }]);
    place("a", A);
    await removedHeard(A);
    const during = unchecked();
    reads[0]!.fail(notFound(A));
    await settle();
    await longAfter();

    expect({ during, shown: shown("a"), offered: readTab("a")!.fileMissing?.suggestedPath, searched: searched(), asked: asked(), unchecked: unchecked() }).toEqual({
      during: true,
      shown: { path: A, text: "hello\n", loading: false, missing: true },
      offered: "archive/a.md",
      searched: ["a.md"],
      asked: [A],
      unchecked: false,
    });
  });

  test("a tab with no unsaved text whose watcher's reload finds the file takes its text and ends the check (control)", async () => {
    place("a", A);
    await removedHeard(A);
    const during = unchecked();
    reads[0]!.answer("fresh\n");
    await settle();
    await longAfter();

    expect({ during, shown: shown("a"), asked: asked(), searched: searched(), unchecked: unchecked() }).toEqual({
      during: true,
      shown: { path: A, text: "fresh\n", loading: false, missing: false },
      asked: [A],
      searched: [],
      unchecked: false,
    });
  });

  test("a tab with no unsaved text whose watcher's reload said nothing of the file is asked again after the wait, and that reload decides (control)", async () => {
    place("a", A);
    await removedHeard(A);
    reads[0]!.fail(new ApiError(500, "disk on fire"));
    await settle();
    const waiting = unchecked();
    // The first wait, then the wait before the watcher's check reads: the reload that asks again is out, short of its stall bound.
    await vi.advanceTimersByTimeAsync(1_150);
    await settle();
    reads[1]!.fail(notFound(A));
    await settle();
    await longAfter();

    expect({ waiting, shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
      waiting: true,
      shown: { path: A, text: "hello\n", loading: false, missing: true },
      asked: [A, A],
      unchecked: false,
    });
  });

  test("a tab missing its file whose watcher's reload finds other text there keeps its own text, no longer missing (control)", async () => {
    place("a", A, "hello\n", { fileMissing: { path: A, fragment: null } });
    await removedHeard(A);
    reads[0]!.answer("other\n");
    await settle();
    await longAfter();

    expect({ shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
      shown: { path: A, text: "hello\n", loading: false, missing: false },
      asked: [A],
      unchecked: false,
    });
  });

  test("a tab holding unsaved text whose read finds no file is marked missing, its text kept (control)", async () => {
    placeTyped();
    const read = holdCheck();
    await removedHeard(A);
    const during = unchecked();
    read.fail(notFound(A));
    await settle();
    await longAfter();

    expect({ during, shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
      during: true,
      shown: { path: A, text: "typed\n", loading: false, missing: true },
      checked: [A],
      unchecked: false,
    });
  });

  test("a tab holding unsaved text whose read finds the file ends the check, its text kept (control)", async () => {
    placeTyped();
    const read = holdCheck();
    await removedHeard(A);
    const during = unchecked();
    read.found();
    await settle();
    await longAfter();

    expect({ during, shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
      during: true,
      shown: { path: A, text: "typed\n", loading: false, missing: false },
      checked: [A],
      unchecked: false,
    });
  });

  test("a tab holding unsaved text whose read said nothing is asked again after the wait, and that read decides (control)", async () => {
    placeTyped();
    const read = holdCheck();
    await removedHeard(A);
    read.fail(new ApiError(500, "disk on fire"));
    await settle();
    const waiting = unchecked();
    await longAfter();

    expect({ waiting, shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
      waiting: true,
      shown: { path: A, text: "typed\n", loading: false, missing: true },
      checked: [A, A],
      unchecked: false,
    });
  });

  /// Every read of the files route a check asks fails with `reason` as it is asked.
  function everyCheckFails(reason: () => unknown): void {
    vi.mocked(api.read).mockImplementation(async (path) => {
      checked.push(path);
      throw reason();
    });
  }

  /// Every read of a whole file the page asks for, a reload's included, fails with `reason` as it is asked.
  function everyLoadFails(reason: () => unknown): void {
    vi.mocked(api.readStream).mockImplementation(async (path) => {
      reads.push({ path, answer: () => {}, fail: () => {} });
      throw reason();
    });
  }

  /// How many reads `count` had seen at each of `times`, in ms from now.
  async function readsAt(times: readonly number[], count: () => number): Promise<number[]> {
    const seen: number[] = [];
    let now = 0;
    for (const time of times) {
      await vi.advanceTimersByTimeAsync(time - now);
      await settle();
      now = time;
      seen.push(count());
    }
    return seen;
  }

  const missingAt = () => readTab("a")!.fileMissing?.path ?? null;
  const diskOnFire = () => new ApiError(500, "disk on fire");

  /// The words that start a later check of the tab's new path.
  const LATER = [
    ["the watcher then says the new path was removed", (path: string) => scheduleMissingFileCheck("a", path)],
    ["a refused attach then asks about the new path", (path: string) => checkFileAfterRefusedAttach("a", path)],
  ] as const;

  describe("the wait of the watcher's word before its check reads", () => {
    test("a tab holding unsaved text renamed while the word that its old path was removed waited, whose new path a refused attach then asks about: that wait ends unread, the tab stays unchecked until the new path's read answers, and its 404 marks the tab missing there", async () => {
      placeTyped();
      scheduleMissingFileCheck("a", A);
      await vi.advanceTimersByTimeAsync(50);
      rekeyTabsForRename(A, B);
      const read = holdCheck();
      const before = vi.getTimerCount();
      checkFileAfterRefusedAttach("a", B);
      const ended = before - vi.getTimerCount();
      // Past the end of the old word's wait.
      await vi.advanceTimersByTimeAsync(100);
      await settle();
      const during = unchecked();
      read.fail(notFound(B));
      await settle();
      await longAfter();

      expect({ ended, during, shown: shown("a"), missingAt: missingAt(), checked, unchecked: unchecked() }).toEqual({
        ended: 1,
        during: true,
        shown: { path: B, text: "typed\n", loading: false, missing: true },
        missingAt: B,
        checked: [B],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text renamed, whose new path the watcher then said was removed, and a refused attach then asks about the path it left: that question ends nothing, and the new path's check reads it and marks the tab missing", async () => {
      placeTyped();
      rekeyTabsForRename(A, B);
      scheduleMissingFileCheck("a", B);
      checkFileAfterRefusedAttach("a", A);
      const during = unchecked();
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      await longAfter();

      expect({ during, shown: shown("a"), missingAt: missingAt(), checked, unchecked: unchecked() }).toEqual({
        during: true,
        shown: { path: B, text: "typed\n", loading: false, missing: true },
        missingAt: B,
        checked: [B],
        unchecked: false,
      });
    });

    test("the watcher's word that the file is back, heard as the check commits the input an editor of the tab holds: the check reads nothing and marks nothing", async () => {
      placeTyped();
      const unregister = registerPendingEditFlush("a", { send: () => cancelMissingFileCheck("a"), hold: () => false });
      try {
        await removedHeard(A);
      } finally {
        unregister();
      }
      await longAfter();

      expect({ shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "typed\n", loading: false, missing: false },
        checked: [],
        unchecked: false,
      });
    });

    test("the watcher's word that the file is back while its word that the file was removed waits: that wait ends, and nothing is read (control)", async () => {
      placeTyped();
      scheduleMissingFileCheck("a", A);
      const before = vi.getTimerCount();
      cancelMissingFileCheck("a");
      const ended = before - vi.getTimerCount();
      const after = unchecked();
      await longAfter();

      expect({ ended, after, shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
        ended: 1,
        after: false,
        shown: { path: A, text: "typed\n", loading: false, missing: false },
        checked: [],
        unchecked: false,
      });
    });
  });

  describe("a check's wait to ask again", () => {
    test.each(LATER)("a tab holding unsaved text renamed while its old path's check waited to ask again, and %s: that wait asks nothing, and the new path's 404 marks the tab missing there", async (_what, word) => {
      placeTyped();
      const first = holdCheck();
      await removedHeard(A);
      first.fail(diskOnFire());
      await settle();
      await vi.advanceTimersByTimeAsync(900);
      rekeyTabsForRename(A, B);
      const second = holdCheck();
      word(B);
      // Past the end of the old check's wait, and past the later word's own wait before it reads.
      await vi.advanceTimersByTimeAsync(400);
      await settle();
      const during = unchecked();
      second.fail(notFound(B));
      await settle();
      await longAfter();

      expect({ during, shown: shown("a"), missingAt: missingAt(), checked, unchecked: unchecked() }).toEqual({
        during: true,
        shown: { path: B, text: "typed\n", loading: false, missing: true },
        missingAt: B,
        checked: [A, B],
        unchecked: false,
      });
    });

    test.each(LATER)("a tab with no unsaved text renamed while its old path's reload waited to ask again, and %s: that wait asks nothing, and the new path's 404 marks the tab missing there", async (_what, word) => {
      place("a", A);
      await removedHeard(A);
      reads[0]!.fail(diskOnFire());
      await settle();
      await vi.advanceTimersByTimeAsync(900);
      rekeyTabsForRename(A, B);
      const check = holdCheck();
      word(B);
      await vi.advanceTimersByTimeAsync(400);
      await settle();
      const during = unchecked();
      // The new path's read: the watcher's reload of the tab, or the refused attach's read at the files route.
      check.fail(notFound(B));
      reads.find((r) => r.path === B)?.fail(notFound(B));
      await settle();
      await longAfter();

      expect({ during, shown: shown("a"), missingAt: missingAt(), read: [...asked(), ...checked], unchecked: unchecked() }).toEqual({
        during: true,
        shown: { path: B, text: "hello\n", loading: false, missing: true },
        missingAt: B,
        read: [A, B],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text renamed away and back while its check waited to ask again: that wait reads nothing at the path the tab is back at, and the check ends", async () => {
      placeTyped();
      const first = holdCheck();
      await removedHeard(A);
      first.fail(diskOnFire());
      await settle();
      rekeyTabsForRename(A, B);
      rekeyTabsForRename(B, A);
      await longAfter();

      expect({ shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "typed\n", loading: false, missing: false },
        checked: [A],
        unchecked: false,
      });
    });

    test("a tab with no unsaved text renamed away and back while its reload waited to ask again: that wait reloads nothing at the path the tab is back at, and the check ends", async () => {
      place("a", A);
      await removedHeard(A);
      reads[0]!.fail(diskOnFire());
      await settle();
      rekeyTabsForRename(A, B);
      rekeyTabsForRename(B, A);
      await longAfter();

      expect({ shown: shown("a"), asked: asked(), checked, unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "hello\n", loading: false, missing: false },
        asked: [A],
        checked: [],
        unchecked: false,
      });
    });

    test.each(LATER)("a tab holding unsaved text renamed while its old path's check waited to ask again, and %s: a read of the new path that says nothing asks again after the first wait, not the longer one the old check had come to", async (_what, word) => {
      placeTyped();
      const first = holdCheck();
      await removedHeard(A);
      first.fail(diskOnFire());
      await settle();
      rekeyTabsForRename(A, B);
      const second = holdCheck();
      word(B);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(checked, "fixture: the new path's read is out").toEqual([A, B]);
      second.fail(diskOnFire());
      await settle();
      // The first wait, and the watcher's own wait before it reads.
      await vi.advanceTimersByTimeAsync(1_200);
      await settle();
      const afterFirstWait = [...checked];
      await longAfter();

      expect({ afterFirstWait, shown: shown("a"), missingAt: missingAt(), unchecked: unchecked() }).toEqual({
        afterFirstWait: [A, B, B],
        shown: { path: B, text: "typed\n", loading: false, missing: true },
        missingAt: B,
        unchecked: false,
      });
    });

    test.each([
      ["a tab holding unsaved text", () => placeTyped(), () => checked.length],
      ["a tab with no unsaved text", () => place("a", A), () => reads.length],
    ] as const)("%s whose watcher's check never hears of the file is asked again after waits that double, each followed by the watcher's own wait (control)", async (_what, open, count) => {
      open();
      everyCheckFails(diskOnFire);
      everyLoadFails(diskOnFire);
      scheduleMissingFileCheck("a", A);
      // Reads at 150 ms, then 1 s, 2 s and 4 s after each read that said nothing, each with the 150 ms wait before it.
      const seen = await readsAt([1_299, 1_301, 3_449, 3_451, 7_599, 7_601], count);
      const after = { missing: readTab("a")!.fileMissing !== null, unchecked: unchecked() };
      forgetFileChecksForTests();

      expect({ seen, after }).toEqual({ seen: [1, 2, 2, 3, 3, 4], after: { missing: false, unchecked: true } });
    });

    test("a check that met a loading tab and took over from an earlier check's wait asks again once the load is over, after the first wait, its own waits then doubling", async () => {
      place("a", A);
      everyCheckFails(diskOnFire);
      // The first move's end asks, and its read says nothing: it waits 1 s.
      await moveWithNoAnswer();
      const reload = reloadTabFromDisk("a");
      await settle();
      // A second move's end meets the tab loading and takes over from the first check's wait with a first wait of its own: 1 s.
      await moveWithNoAnswer();
      reads[0]!.fail(diskOnFire());
      await reload;
      await settle();
      expect({ checked, loading: readTab("a")!.loading }, "fixture: the Reload failed, and the files route was read once").toEqual({ checked: [A], loading: false });
      // Reads at 1 s, then 2 s and 4 s after each read that said nothing.
      const seen = await readsAt([999, 1_001, 2_999, 3_001, 6_999, 7_001], () => checked.length);
      forgetFileChecksForTests();

      expect(seen).toEqual([1, 2, 2, 3, 3, 4]);
    });

    test("a tab whose refused attach's read said nothing, asked about by a later refused attach while a Reload of it reads, the Reload failing: the later check reads once its own first wait runs out, not the longer one the earlier check had come to, and its 404 marks the tab missing", async () => {
      place("a", A);
      const first = holdCheck();
      checkFileAfterRefusedAttach("a", A);
      await settle();
      expect(checked, "fixture: the refused attach asked the files route").toEqual([A]);
      first.fail(diskOnFire());
      await settle();
      const reload = reloadTabFromDisk("a");
      await settle();
      // Halfway through the earlier check's first wait, the later refused attach meets the tab loading.
      await vi.advanceTimersByTimeAsync(500);
      checkFileAfterRefusedAttach("a", A);
      reads[0]!.fail(diskOnFire());
      await reload;
      await settle();
      expect({ checked, loading: readTab("a")!.loading }, "fixture: the Reload failed, and the files route was read once").toEqual({ checked: [A], loading: false });
      // In ms from the later refused attach; the files route finds no file at the path.
      const seen = await readsAt([999, 1_001, 1_999, 2_001], () => checked.length);
      await longAfter();

      expect({ seen, checked, missingAt: missingAt(), unchecked: unchecked() }).toEqual({
        seen: [1, 2, 2, 2],
        checked: [A, A],
        missingAt: A,
        unchecked: false,
      });
    });

    test("a refused attach's check whose read said nothing, its first wait running out while a Reload of the tab reads, the Reload then failing: the same check reads once its next wait, twice the first, runs out, and its wait after that is twice that again (control)", async () => {
      place("a", A);
      everyCheckFails(diskOnFire);
      checkFileAfterRefusedAttach("a", A);
      await settle();
      expect(checked, "fixture: the refused attach asked the files route").toEqual([A]);
      // Its read said nothing, so it waits 1 s; a Reload begins halfway through that wait.
      await vi.advanceTimersByTimeAsync(500);
      const reload = reloadTabFromDisk("a");
      await settle();
      // The first wait runs out on the tab loading: the check waits again, 2 s.
      await vi.advanceTimersByTimeAsync(500);
      await settle();
      const atFirstWait = [...checked];
      reads[0]!.fail(diskOnFire());
      await reload;
      await settle();
      // In ms from the end of the first wait: a read at 2 s, then 4 s after it the next.
      const seen = await readsAt([1_999, 2_001, 5_999, 6_001], () => checked.length);
      forgetFileChecksForTests();

      expect({ atFirstWait, seen }).toEqual({ atFirstWait: [A], seen: [1, 2, 2, 3] });
    });
  });

  describe("the watcher's read of a tab holding unsaved text, answered once the tab moved or a later load read the file", () => {
    test("a tab renamed while the read of its old path was out, whose new path a Reload then found gone: the old path's 200 leaves the tab missing at the new path", async () => {
      placeTyped();
      const stale = holdCheck();
      await removedHeard(A);
      rekeyTabsForRename(A, B);
      const reload = reloadTabFromDisk("a");
      await settle();
      reads[0]!.fail(notFound(B));
      await reload;
      await settle();
      const marked = missingAt();
      stale.found();
      await settle();
      await longAfter();

      expect({ marked, missingAt: missingAt(), shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
        marked: B,
        missingAt: B,
        shown: { path: B, text: "typed\n", loading: false, missing: true },
        checked: [A],
        unchecked: false,
      });
    });

    test("a tab renamed away and back while the read was out: a read that said nothing asks nothing again, and the check ends", async () => {
      placeTyped();
      const stale = holdCheck();
      await removedHeard(A);
      rekeyTabsForRename(A, B);
      rekeyTabsForRename(B, A);
      stale.fail(diskOnFire());
      await settle();
      const after = unchecked();
      await longAfter();

      expect({ after, shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
        after: false,
        shown: { path: A, text: "typed\n", loading: false, missing: false },
        checked: [A],
        unchecked: false,
      });
    });

    test("a Reload that found no file while the read was out: the read's 200, heard after it, leaves the tab missing", async () => {
      placeTyped();
      const stale = holdCheck();
      await removedHeard(A);
      const reload = reloadTabFromDisk("a");
      await settle();
      reads[0]!.fail(notFound(A));
      await reload;
      await settle();
      const marked = shown("a");
      stale.found();
      await settle();
      await longAfter();

      expect({ marked, after: shown("a"), checked, unchecked: unchecked() }).toEqual({
        marked: { path: A, text: "typed\n", loading: false, missing: true },
        after: { path: A, text: "typed\n", loading: false, missing: true },
        checked: [A],
        unchecked: false,
      });
    });

    test("a tab missing its file whose Reload, begun after the read went out, failed: the read's 200, heard after it, leaves the tab missing as the Reload left it (control)", async () => {
      place("a", A, "hello\n", { content: "typed\n", fileMissing: { path: A, fragment: null } });
      const stale = holdCheck();
      await removedHeard(A);
      const reload = reloadTabFromDisk("a");
      await settle();
      reads[0]!.fail(diskOnFire());
      await reload;
      await settle();
      const failed = shown("a");
      stale.found();
      await settle();
      await longAfter();

      expect({ failed, after: shown("a"), checked, unchecked: unchecked() }).toEqual({
        failed: { path: A, text: "typed\n", loading: false, missing: true },
        after: { path: A, text: "typed\n", loading: false, missing: true },
        checked: [A],
        unchecked: false,
      });
    });

    test("its 404 heard while a Reload still reads marks nothing; the Reload's failure has the file read again, and that read marks it missing with its text kept", async () => {
      placeTyped();
      const stale = holdCheck();
      await removedHeard(A);
      const reload = reloadTabFromDisk("a");
      await settle();
      stale.fail(notFound(A));
      await settle();
      const during = shown("a");
      reads[0]!.fail(diskOnFire());
      await reload;
      await settle();
      await longAfter();

      expect({ during, after: shown("a"), checked, unchecked: unchecked() }).toEqual({
        during: { path: A, text: "typed\n", loading: true, missing: false },
        after: { path: A, text: "typed\n", loading: false, missing: true },
        checked: [A, A],
        unchecked: false,
      });
    });

    test("a tab missing its file whose read finds the file there is no longer missing, its text kept (control)", async () => {
      place("a", A, "hello\n", { content: "typed\n", fileMissing: { path: A, fragment: null } });
      files.set(A, "hello\n");
      await removedHeard(A);
      await longAfter();

      expect({ shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "typed\n", loading: false, missing: false },
        checked: [A],
        unchecked: false,
      });
    });

    test("a read that finds no file marks the tab missing, and the one file of its name found elsewhere is offered in its place (control)", async () => {
      vi.mocked(api.search).mockResolvedValue([{ path: "archive/a.md", is_dir: false, mtime: null, size: 0 }]);
      placeTyped();
      await removedHeard(A);
      await longAfter();

      expect({ shown: shown("a"), offered: readTab("a")!.fileMissing?.suggestedPath, searched: searched(), checked }).toEqual({
        shown: { path: A, text: "typed\n", loading: false, missing: true },
        offered: "archive/a.md",
        searched: ["a.md"],
        checked: [A],
      });
    });
  });

  describe("the watcher's reload of a tab with no unsaved text looks the file up for the tab it marked missing alone", () => {
    test.each([
      ["closed and opened again under its id, missing its file too", async () => {
        await closeTab(PANE, "a", { force: true });
        place("a", A, "other\n", { fileMissing: { path: A, fragment: null } });
      }],
      ["renamed away", async () => {
        rekeyTabsForRename(A, B);
      }],
    ] as const)("a tab missing its file, %s while the reload read: the reload's end looks nothing up and offers nothing", async (_what, change) => {
      vi.mocked(api.search).mockResolvedValue([{ path: "archive/a.md", is_dir: false, mtime: null, size: 0 }]);
      place("a", A, "hello\n", { fileMissing: { path: A, fragment: null } });
      await removedHeard(A);
      expect(asked(), "fixture: the watcher's check reloads the tab").toEqual([A]);
      await change();
      await settle();
      reads[0]!.fail(notFound(A));
      await settle();
      await longAfter();

      expect({ offered: readTab("a")!.fileMissing?.suggestedPath ?? null, searched: searched() }).toEqual({
        offered: null,
        searched: [],
      });
    });
  });

  /// The page moves the tab's file from `from` to `to`, and the server answers the move.
  async function moveAnswered(from: string, to: string): Promise<void> {
    const { done, request } = await sendMove(from, to);
    request.answer(renamed(from, to));
    await done;
    await settle();
  }

  /// A tab holding unsaved text whose watcher's read found no file while a Reload of it read: the check waits to ask again, and the Reload's read, `reads[0]`, is still out.
  async function goneWhileReloading(): Promise<{ reload: Promise<void> }> {
    placeTyped();
    const stale = holdCheck();
    await removedHeard(A);
    const reload = reloadTabFromDisk("a");
    await settle();
    stale.fail(notFound(A));
    await settle();
    return { reload };
  }

  /// The two tabs a check of the watcher asks for: one holding unsaved text, whose check reads the files route, and one with none, whose check reloads it.
  const KINDS = [
    ["a tab holding unsaved text whose watcher's read", async () => {
      placeTyped();
      const first = holdCheck();
      await removedHeard(A);
      first.fail(diskOnFire());
      await settle();
    }, () => checked.length],
    ["a tab with no unsaved text whose watcher's reload", async () => {
      place("a", A);
      await removedHeard(A);
      reads[0]!.fail(diskOnFire());
      await settle();
    }, () => reads.length],
  ] as const;

  describe("the watcher's check acts for the tab as its word found it, through the wait before it reads and each wait to ask again", () => {
    /// The Reload completes `ms` after the read's 404, the tab's own text, and a reload that asks again then is answered with other text.
    async function reloadInstallsAfter(ms: number): Promise<void> {
      const { reload } = await goneWhileReloading();
      await vi.advanceTimersByTimeAsync(ms);
      await settle();
      reads[0]!.answer("typed\n");
      await reload;
      await settle();
      const installed = { shown: shown("a"), saved: readTab("a")!.saved };
      // To the end of the watcher's wait before a read that follows the wait to ask again.
      await vi.advanceTimersByTimeAsync(1_150 - ms);
      await settle();
      reads[1]?.answer("replaced\n");
      await settle();
      await longAfter();

      expect({ installed, shown: shown("a"), saved: readTab("a")!.saved, asked: asked(), checked, unchecked: unchecked() }).toEqual({
        installed: { shown: { path: A, text: "typed\n", loading: false, missing: false }, saved: "typed\n" },
        shown: { path: A, text: "typed\n", loading: false, missing: false },
        saved: "typed\n",
        asked: [A],
        checked: [A],
        unchecked: false,
      });
    }

    test("a tab holding unsaved text whose read found no file while a Reload read, the Reload installing just after the wait to ask again ran out: nothing more is read or reloaded, and the tab keeps what the Reload installed", async () => {
      await reloadInstallsAfter(1_001);
    });

    test("a tab holding unsaved text whose read found no file while a Reload read, the Reload installing just before the wait to ask again ran out: nothing more is read or reloaded, and the tab keeps what the Reload installed (control)", async () => {
      await reloadInstallsAfter(999);
    });

    test("a tab holding unsaved text whose read found no file while a Reload read, the Reload failing, then closed and opened again under its id once the wait to ask again ran out: nothing is read for the tab opened again, and it is not marked missing", async () => {
      const { reload } = await goneWhileReloading();
      reads[0]!.fail(diskOnFire());
      await reload;
      await settle();
      // Past the wait to ask again, short of the watcher's wait before it reads.
      await vi.advanceTimersByTimeAsync(1_050);
      await settle();
      await closeTab(PANE, "a", { force: true });
      place("a", A, "hello\n", { content: "other\n" });
      await settle();
      const before = checked.length;
      await longAfter();

      expect({ shown: shown("a"), readAfter: checked.slice(before), unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "other\n", loading: false, missing: false },
        readAfter: [],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text whose read found no file while a Reload read, the Reload failing, then moved away and back by the page once the wait to ask again ran out: the file is not read again, and the tab is not marked missing", async () => {
      const { reload } = await goneWhileReloading();
      reads[0]!.fail(diskOnFire());
      await reload;
      await settle();
      await vi.advanceTimersByTimeAsync(1_050);
      await settle();
      const before = checked.length;
      await moveAnswered(A, B);
      await moveAnswered(B, A);
      await longAfter();

      expect({ shown: shown("a"), readAfter: checked.slice(before), unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "typed\n", loading: false, missing: false },
        readAfter: [],
        unchecked: false,
      });
    });

    test.each(KINDS)("%s said nothing, then the tab moved away and back by the page once the wait to ask again ran out: nothing more is read, and the check ends", async (_what, begin, count) => {
      await begin();
      await vi.advanceTimersByTimeAsync(1_050);
      await settle();
      const before = count();
      await moveAnswered(A, B);
      await moveAnswered(B, A);
      await longAfter();

      expect({ path: readTab("a")!.path, missing: readTab("a")!.fileMissing !== null, more: count() - before, unchecked: unchecked() }).toEqual({
        path: A,
        missing: false,
        more: 0,
        unchecked: false,
      });
    });

    test("a tab holding unsaved text whose read said nothing, closed and opened again under its id once the wait to ask again ran out: nothing is read for the tab opened again, and it is not marked missing", async () => {
      await KINDS[0][1]();
      await vi.advanceTimersByTimeAsync(1_050);
      await settle();
      await closeTab(PANE, "a", { force: true });
      place("a", A, "hello\n", { content: "other\n" });
      await settle();
      const before = checked.length;
      await longAfter();

      expect({ shown: shown("a"), readAfter: checked.slice(before), unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "other\n", loading: false, missing: false },
        readAfter: [],
        unchecked: false,
      });
    });

    test("a tab with no unsaved text whose watcher's reload said nothing, given newer text by a Reload once the wait to ask again ran out: the check reloads nothing over it", async () => {
      await KINDS[1][1]();
      await vi.advanceTimersByTimeAsync(1_050);
      await settle();
      const reload = reloadTabFromDisk("a");
      await settle();
      reads[1]!.answer("fresh\n");
      await reload;
      await settle();
      await vi.advanceTimersByTimeAsync(100);
      await settle();
      reads[2]?.answer("replaced\n");
      await settle();
      await longAfter();

      expect({ shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "fresh\n", loading: false, missing: false },
        asked: [A, A],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text renamed away and back while its check waited to ask again: the check ends as that wait runs out, before the watcher's wait to read again (control)", async () => {
      await KINDS[0][1]();
      rekeyTabsForRename(A, B);
      rekeyTabsForRename(B, A);
      await vi.advanceTimersByTimeAsync(1_001);
      await settle();
      const ended = !unchecked();
      await longAfter();

      expect({ ended, shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
        ended: true,
        shown: { path: A, text: "typed\n", loading: false, missing: false },
        checked: [A],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text renamed away and back while the watcher's word that its file was removed waited: nothing is read, and the check ends", async () => {
      placeTyped();
      scheduleMissingFileCheck("a", A);
      await vi.advanceTimersByTimeAsync(50);
      rekeyTabsForRename(A, B);
      rekeyTabsForRename(B, A);
      await longAfter();

      expect({ shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "typed\n", loading: false, missing: false },
        checked: [],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text closed and opened again under its id while the watcher's word that its file was removed waited: nothing is read for the tab opened again, and it is not marked missing", async () => {
      placeTyped();
      scheduleMissingFileCheck("a", A);
      await vi.advanceTimersByTimeAsync(50);
      await closeTab(PANE, "a", { force: true });
      place("a", A, "hello\n", { content: "other\n" });
      await settle();
      await longAfter();

      expect({ shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "other\n", loading: false, missing: false },
        checked: [],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text whose editor's input, committed as the watcher's check reads, renames it to a file that is there: nothing is read of the path it left, and it is not marked missing", async () => {
      placeTyped();
      files.set(B, "hello\n");
      const unregister = registerPendingEditFlush("a", { send: () => rekeyTabsForRename(A, B), hold: () => false });
      try {
        await removedHeard(A);
      } finally {
        unregister();
      }
      await longAfter();

      expect({ shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
        shown: { path: B, text: "typed\n", loading: false, missing: false },
        checked: [],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text renamed while the watcher's read of its new path was out, then the watcher's word that the path it left was removed: that word ends nothing of the new path's check, whose 404 marks the tab missing", async () => {
      placeTyped();
      rekeyTabsForRename(A, B);
      const read = holdCheck();
      await removedHeard(B);
      scheduleMissingFileCheck("a", A);
      read.fail(notFound(B));
      await settle();
      await longAfter();

      expect({ shown: shown("a"), missingAt: missingAt(), checked, unchecked: unchecked() }).toEqual({
        shown: { path: B, text: "typed\n", loading: false, missing: true },
        missingAt: B,
        checked: [B],
        unchecked: false,
      });
    });
  });

  describe("a check that meets a tab's load reading", () => {
    test.each([
      ["its answer comes before the new path's check asks", true],
      ["its answer is held past the new path's check (control)", false],
    ] as const)("a tab holding unsaved text moved while its watcher's read asked again was out, whose folder's move then ends with no answer while a Reload of the new path reads, the Reload failing; %s: the new path's check reads and marks the tab missing there", async (_what, early) => {
      await KINDS[0][1]();
      const again = holdCheck();
      await vi.advanceTimersByTimeAsync(1_150);
      await settle();
      expect(checked, "fixture: the read asked again is out").toEqual([A, A]);
      await moveAnswered(A, B);
      const reload = reloadTabFromDisk("a");
      await settle();
      await moveWithNoAnswer();
      reads.at(-1)!.fail(diskOnFire());
      await reload;
      await settle();
      if (early) again.found();
      await settle();
      const waiting = unchecked();
      await vi.advanceTimersByTimeAsync(2_100);
      await settle();
      if (!early) again.found();
      await settle();
      await longAfter();

      expect({ waiting, checked, missingAt: missingAt(), unchecked: unchecked() }).toEqual({
        waiting: true,
        checked: [A, A, B],
        missingAt: B,
        unchecked: false,
      });
    });

    test.each(KINDS)("%s said nothing, moved once the wait to ask again ran out, whose folder's move then ends with no answer while a Reload of the new path reads, the Reload failing: the old path's wait ends nothing of the new path's check, which reads and marks the tab missing there", async (_what, begin) => {
      await begin();
      const before = checked.length;
      await vi.advanceTimersByTimeAsync(1_050);
      await settle();
      await moveAnswered(A, B);
      const reload = reloadTabFromDisk("a");
      await settle();
      await moveWithNoAnswer();
      reads.at(-1)!.fail(diskOnFire());
      await reload;
      await settle();
      const waiting = unchecked();
      await longAfter();

      expect({ waiting, readAfter: checked.slice(before), missingAt: missingAt(), unchecked: unchecked() }).toEqual({
        waiting: true,
        readAfter: [B],
        missingAt: B,
        unchecked: false,
      });
    });

    test("a tab holding unsaved text moved while its move's end's read of its old path was out, whose folder's move then ends with no answer while a Reload of the new path reads, the Reload failing: the old path's answer ends nothing of the new path's check, which reads and marks the tab missing there", async () => {
      placeTyped();
      const first = holdCheck();
      await moveWithNoAnswer();
      expect(checked, "fixture: the move's end asked the files route").toEqual([A]);
      await moveAnswered(A, B);
      const reload = reloadTabFromDisk("a");
      await settle();
      await moveWithNoAnswer();
      reads.at(-1)!.fail(diskOnFire());
      await reload;
      await settle();
      first.found();
      await settle();
      const waiting = unchecked();
      await longAfter();

      expect({ waiting, checked, missingAt: missingAt(), unchecked: unchecked() }).toEqual({
        waiting: true,
        checked: [A, B],
        missingAt: B,
        unchecked: false,
      });
    });

    test("a move's end that asks about a tab whose Reload reads, no other check of the tab under way, the Reload failing: the check waits the load out, reads once it failed, and marks the tab missing", async () => {
      place("a", A);
      const reload = reloadTabFromDisk("a");
      await settle();
      await moveWithNoAnswer();
      const during = { unchecked: unchecked(), checked: [...checked] };
      reads[0]!.fail(diskOnFire());
      await reload;
      await settle();
      await longAfter();

      expect({ during, shown: shown("a"), missingAt: missingAt(), checked, unchecked: unchecked() }).toEqual({
        during: { unchecked: true, checked: [] },
        shown: { path: A, text: "hello\n", loading: false, missing: true },
        missingAt: A,
        checked: [A],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text whose read found no file while a Reload read, the Reload still reading across waits to ask again: nothing more is read while it reads, the tab stays loading and unchecked, and the Reload's text is installed", async () => {
      const { reload } = await goneWhileReloading();
      // Two waits to ask again, each with the watcher's wait before it reads.
      await vi.advanceTimersByTimeAsync(3_500);
      await settle();
      const during = { shown: shown("a"), unchecked: unchecked(), checked: [...checked] };
      reads[0]!.answer("reload\n");
      await reload;
      await settle();
      await longAfter();

      expect({ during, after: shown("a"), checked, unchecked: unchecked() }).toEqual({
        during: { shown: { path: A, text: "typed\n", loading: true, missing: false }, unchecked: true, checked: [A] },
        after: { path: A, text: "reload\n", loading: false, missing: false },
        checked: [A],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text whose read found no file while a Reload read, the Reload still reading across waits to ask again and then failing: the file is read once it failed, and its 404 marks the tab missing with its text kept", async () => {
      const { reload } = await goneWhileReloading();
      await vi.advanceTimersByTimeAsync(3_500);
      await settle();
      const during = { shown: shown("a"), checked: [...checked] };
      reads[0]!.fail(diskOnFire());
      await reload;
      await settle();
      await longAfter();

      expect({ during, after: shown("a"), checked, unchecked: unchecked() }).toEqual({
        during: { shown: { path: A, text: "typed\n", loading: true, missing: false }, checked: [A] },
        after: { path: A, text: "typed\n", loading: false, missing: true },
        checked: [A, A],
        unchecked: false,
      });
    });
  });

  describe("a check whose word passes to a live session", () => {
    test.each([
      ["a tab holding unsaved text", "notes/a.md", "typed\n"],
      ["a drawing with no unsaved text", "notes/a.excalidraw", "hello\n"],
    ] as const)("%s whose watcher's check said nothing, its live session connecting as the check asks again and then attached: the check ends with the word passed to the session, and nothing more is read", async (_what, path, text) => {
      place("a", path, "hello\n", { content: text });
      everyCheckFails(diskOnFire);
      everyLoadFails(diskOnFire);
      scheduleMissingFileCheck("a", path);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      const first = checked.length + reads.length;
      setTabDocState(readTab("a")!, { state: "connecting", peers: 0 });
      await vi.advanceTimersByTimeAsync(1_000);
      await settle();
      const passed = unchecked();
      setTabDocState(readTab("a")!, { state: "attached", peers: 0 });
      await vi.advanceTimersByTimeAsync(65_000);
      await settle();

      expect({ first, passed, read: checked.length + reads.length, unchecked: unchecked() }).toEqual({
        first: 1,
        passed: true,
        read: 1,
        unchecked: false,
      });
    });
  });

  describe("the watcher's word heard afresh as a live session takes the tab", () => {
    test.each([
      ["a tab holding unsaved text whose watcher's check said nothing", async () => {
        scheduleMissingFileCheck("a", A);
        await vi.advanceTimersByTimeAsync(150);
        await settle();
      }],
      ["a tab holding unsaved text whose move's end's check said nothing", async () => {
        await moveWithNoAnswer();
      }],
    ] as const)("%s, the word heard as its live session connects and then attached: the check ends with the word passed to the session, and nothing more is read", async (_what, begin) => {
      placeTyped();
      everyCheckFails(diskOnFire);
      await begin();
      const first = checked.length;
      setTabDocState(readTab("a")!, { state: "connecting", peers: 0 });
      scheduleMissingFileCheck("a", A);
      await settle();
      const passed = unchecked();
      setTabDocState(readTab("a")!, { state: "attached", peers: 0 });
      await vi.advanceTimersByTimeAsync(65_000);
      await settle();

      expect({ first, passed, read: checked.length, unchecked: unchecked() }).toEqual({
        first: 1,
        passed: true,
        read: 1,
        unchecked: false,
      });
    });

    test("a tab moved away from the path the word names, its refused attach's check of the path it is at waiting to ask again: the word ends nothing of that check, whose read then marks the tab missing there (control)", async () => {
      placeTyped();
      rekeyTabsForRename(A, B);
      const first = holdCheck();
      checkFileAfterRefusedAttach("a", B);
      await settle();
      first.fail(diskOnFire());
      await settle();
      setTabDocState(readTab("a")!, { state: "connecting", peers: 0 });
      scheduleMissingFileCheck("a", A);
      await settle();
      setTabDocState(readTab("a")!, { state: "attached", peers: 0 });
      await settle();
      await longAfter();

      expect({ checked, missingAt: missingAt(), unchecked: unchecked() }).toEqual({
        checked: [B, B],
        missingAt: B,
        unchecked: false,
      });
    });
  });

  /// The watcher's frame that another writer's change of `kind` reached the file at `path`.
  function watched(kind: "Removed" | "Created", path: string): void {
    onWatchEvent({ event: { kind, path } });
  }

  /// The server's refusal of a conditional write whose file is gone: no time on disk, and no session's conflict.
  function goneRefusal(): ApiError {
    return new ApiError(409, "file changed on disk since it was read", {
      error: "file changed on disk since it was read",
      code: "write_conflict",
      current_mtime: null,
      disk_conflicted: false,
    });
  }

  describe("the watcher's read of a tab holding unsaved text, answered once a save found its file gone", () => {
    test("a save whose own read found no file while the watcher's read was out: the watcher's 200, heard after it, leaves the tab missing", async () => {
      placeTyped();
      const stale = holdCheck();
      await removedHeard(A);
      expect(checked, "fixture: the watcher's read is out").toEqual([A]);
      vi.spyOn(api, "write").mockRejectedValue(goneRefusal());
      await saveTab(readTab("a")!);
      await settle();
      const saved = { missingAt: missingAt(), unchecked: unchecked() };
      stale.found();
      await settle();
      await longAfter();

      expect({ saved, missingAt: missingAt(), unchecked: unchecked(), shown: shown("a"), checked }).toEqual({
        saved: { missingAt: A, unchecked: false },
        missingAt: A,
        unchecked: false,
        shown: { path: A, text: "typed\n", loading: false, missing: true },
        checked: [A, A],
      });
    });

    test("a save that found no file before the watcher's word: the watcher's read finds the file back, and the tab is no longer missing (control)", async () => {
      placeTyped();
      vi.spyOn(api, "write").mockRejectedValue(goneRefusal());
      await saveTab(readTab("a")!);
      await settle();
      const saved = missingAt();
      files.set(A, "hello\n");
      await removedHeard(A);
      await longAfter();

      expect({ saved, missingAt: missingAt(), shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
        saved: A,
        missingAt: null,
        shown: { path: A, text: "typed\n", loading: false, missing: false },
        checked: [A, A],
        unchecked: false,
      });
    });
  });

  describe("the watcher's reload of a tab with no unsaved text, its file said to be created while the reload read", () => {
    test.each([
      ["a tab showing its file, the reload answering other text", "old response\n", false],
      ["a tab showing its file, the reload answering the tab's own text", "hello\n", false],
      ["a tab missing its file", "old response\n", true],
    ] as const)("%s: nothing is installed, and the tab keeps its text, the changed-on-disk banner and its missing state", async (_what, answered, missing) => {
      place("a", A, "hello\n", missing ? { fileMissing: { path: A, fragment: null } } : {});
      watched("Removed", A);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(asked(), "fixture: the watcher's check reloads the tab").toEqual([A]);
      watched("Created", A);
      const flagged = { banner: readTab("a")!.externalChange, unchecked: unchecked() };
      reads[0]!.answer(answered);
      await settle();
      await longAfter();

      expect({ flagged, shown: shown("a"), saved: readTab("a")!.saved, banner: readTab("a")!.externalChange, asked: asked(), unchecked: unchecked() }).toEqual({
        flagged: { banner: true, unchecked: false },
        shown: { path: A, text: "hello\n", loading: false, missing },
        saved: "hello\n",
        banner: true,
        asked: [A],
        unchecked: false,
      });
    });

    test("a Reload asked for once the file was said to be created installs the file's text and ends the banner, a Reload that finds no file marks the tab missing, and a first open installs its file's text (control)", async () => {
      place("a", A);
      watched("Removed", A);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      watched("Created", A);
      reads[0]!.answer("old response\n");
      await settle();
      const reload = reloadTabFromDisk("a");
      await settle();
      reads[1]!.answer("fresh\n");
      await reload;
      await settle();
      const reloaded = { shown: shown("a"), banner: readTab("a")!.externalChange };
      const again = reloadTabFromDisk("a");
      await settle();
      reads[2]!.fail(notFound(A));
      await again;
      await settle();
      const opened = await open("notes/c.md");
      reads[3]!.answer("c\n");
      await settle();

      expect({ reloaded, gone: shown("a"), opened: shown(opened), asked: asked() }).toEqual({
        reloaded: { shown: { path: A, text: "fresh\n", loading: false, missing: false }, banner: false },
        gone: { path: A, text: "fresh\n", loading: false, missing: true },
        opened: { path: "notes/c.md", text: "c\n", loading: false, missing: false },
        asked: [A, A, A, "notes/c.md"],
      });
    });
  });

  describe("the watcher's reload of a tab with no unsaved text, superseded by a Reload before it heard of the file", () => {
    /// A tab with no unsaved text whose watcher's reload, `reads[0]`, found no file once a Reload, `reads[1]`, superseded it: the Reload still reads.
    async function supersededGone(): Promise<{ reload: Promise<void> }> {
      place("a", A);
      await removedHeard(A);
      const reload = reloadTabFromDisk("a");
      await settle();
      expect(asked(), "fixture: the watcher's reload and the Reload are out").toEqual([A, A]);
      reads[0]!.fail(notFound(A));
      await settle();
      return { reload };
    }

    test("the Reload failing: the tab stays unchecked, and the check reloads once the Reload failed, whose 404 marks the tab missing", async () => {
      const { reload } = await supersededGone();
      const during = { shown: shown("a"), unchecked: unchecked() };
      reads[1]!.fail(diskOnFire());
      await reload;
      await settle();
      const failed = unchecked();
      // The wait to ask again, and the watcher's wait before it reloads.
      await vi.advanceTimersByTimeAsync(1_150);
      await settle();
      reads[2]?.fail(notFound(A));
      await settle();
      await longAfter();

      expect({ during, failed, shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
        during: { shown: { path: A, text: "hello\n", loading: true, missing: false }, unchecked: true },
        failed: true,
        shown: { path: A, text: "hello\n", loading: false, missing: true },
        asked: [A, A, A],
        unchecked: false,
      });
    });

    test("the Reload still reading past the wait to ask again, then installing: nothing more is reloaded, and the tab keeps what the Reload installed", async () => {
      const { reload } = await supersededGone();
      await vi.advanceTimersByTimeAsync(1_200);
      await settle();
      const during = { asked: asked(), unchecked: unchecked() };
      reads[1]!.answer("fresh\n");
      await reload;
      await settle();
      await longAfter();

      expect({ during, shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
        during: { asked: [A, A], unchecked: true },
        shown: { path: A, text: "fresh\n", loading: false, missing: false },
        asked: [A, A],
        unchecked: false,
      });
    });

    test("the Reload still reading past the wait to ask again, then failing: the check reloads once its next wait, twice the first, and the watcher's wait have run out, and that reload's 404 marks the tab missing (control)", async () => {
      const { reload } = await supersededGone();
      // Past the first wait to ask again, and past a watcher's wait after it.
      await vi.advanceTimersByTimeAsync(1_200);
      await settle();
      reads[1]!.fail(diskOnFire());
      await reload;
      await settle();
      // The next wait ends 3 s after the watcher's reload found no file, and the watcher's wait 150 ms after that.
      const seen = await readsAt([1_949, 1_951], () => reads.length);
      reads[2]?.fail(notFound(A));
      await settle();
      await longAfter();

      expect({ seen, shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
        seen: [2, 3],
        shown: { path: A, text: "hello\n", loading: false, missing: true },
        asked: [A, A, A],
        unchecked: false,
      });
    });

    test("the Reload finding no file: the tab is marked missing once, and nothing more is reloaded (control)", async () => {
      const { reload } = await supersededGone();
      reads[1]!.fail(notFound(A));
      await reload;
      await settle();
      await longAfter();

      expect({ shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "hello\n", loading: false, missing: true },
        asked: [A, A],
        unchecked: false,
      });
    });

    test("the Reload installing before the watcher's reload found no file: the check ends at once, and nothing more is reloaded (control)", async () => {
      place("a", A);
      await removedHeard(A);
      const reload = reloadTabFromDisk("a");
      await settle();
      reads[1]!.answer("fresh\n");
      await reload;
      await settle();
      reads[0]!.fail(notFound(A));
      await settle();
      const ended = !unchecked();
      await longAfter();

      expect({ ended, shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
        ended: true,
        shown: { path: A, text: "fresh\n", loading: false, missing: false },
        asked: [A, A],
        unchecked: false,
      });
    });

    test("a watcher's reload the page's own move cut short, no other load begun since: the check ends at once, and the tab is read where the move took it (control)", async () => {
      place("a", A);
      await removedHeard(A);
      const { done, request } = await sendMove(A, B);
      reads[0]!.fail(notFound(A));
      await settle();
      const ended = !unchecked();
      request.answer(renamed(A, B));
      await done;
      await settle();
      reads[1]?.answer("hello\n");
      await settle();
      await longAfter();

      expect({ ended, shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
        ended: true,
        shown: { path: B, text: "hello\n", loading: false, missing: false },
        asked: [A, B],
        unchecked: false,
      });
    });
  });

  describe("the watcher's reload of a tab with no unsaved text that failed, its tab moved by the page between the reload's end and the check's", () => {
    test("the move's listing let go two turns after the reload's failure: the check ends, and nothing is reloaded at either path (control)", async () => {
      place("a", A);
      await removedHeard(A);
      holdListing();
      const { done, request } = await sendMove(A, B);
      request.answer(renamed(A, B));
      await settle();
      reads[0]!.fail(diskOnFire());
      await Promise.resolve();
      await Promise.resolve();
      finishListing();
      await done;
      await settle();

      expect({ path: readTab("a")!.path, asked: asked(), unchecked: unchecked() }).toEqual({ path: B, asked: [A], unchecked: false });
    });

    test("the move's answer delivered in the turn the reload fails: the check ends, and nothing is reloaded at either path (control)", async () => {
      place("a", A);
      await removedHeard(A);
      const { done, request } = await sendMove(A, B);
      reads[0]!.fail(diskOnFire());
      request.answer(renamed(A, B));
      await done;
      await settle();

      expect({ path: readTab("a")!.path, asked: asked(), unchecked: unchecked() }).toEqual({ path: B, asked: [A], unchecked: false });
    });
  });

  describe("the lookup of a missing tab's file elsewhere offers what it found to the tab it looked for alone", () => {
    /// Holds each lookup the page asks for from here: the steps that answer them with the paths found, in the order asked.
    function holdLookups(): Array<(paths: string[]) => void> {
      const held: Array<(paths: string[]) => void> = [];
      vi.mocked(api.search).mockImplementation(() => new Promise((resolve) => {
        held.push((paths) => resolve(paths.map((path) => ({ path, is_dir: false, mtime: null, size: 0 }))));
      }));
      return held;
    }

    const offered = () => readTab("a")!.fileMissing?.suggestedPath ?? null;

    test("a tab with no unsaved text marked missing by the watcher's reload, closed while the lookup was out and opened again under its id, missing its file too: the lookup's answer offers nothing to the tab opened again", async () => {
      const lookups = holdLookups();
      place("a", A);
      await removedHeard(A);
      reads[0]!.fail(notFound(A));
      await settle();
      expect(searched(), "fixture: the lookup is out").toEqual(["a.md"]);
      await closeTab(PANE, "a", { force: true });
      place("a", A, "other\n", { fileMissing: { path: A, fragment: null } });
      await settle();
      lookups[0]!(["archive/a.md"]);
      await settle();
      await longAfter();

      expect({ offered: offered(), shown: shown("a") }).toEqual({
        offered: null,
        shown: { path: A, text: "other\n", loading: false, missing: true },
      });
    });

    test("a tab holding unsaved text told again that its file is gone while the first lookup was out: the first lookup's answer, heard last, leaves the place the later one found", async () => {
      const lookups = holdLookups();
      placeTyped();
      await removedHeard(A);
      await removedHeard(A);
      expect({ searched: searched(), checked }, "fixture: two reads found no file, each with its lookup out").toEqual({ searched: ["a.md", "a.md"], checked: [A, A] });
      lookups[1]!(["new/a.md"]);
      await settle();
      const later = offered();
      lookups[0]!(["old/a.md"]);
      await settle();
      await longAfter();

      expect({ later, offered: offered(), missingAt: missingAt() }).toEqual({ later: "new/a.md", offered: "new/a.md", missingAt: A });
    });
  });

  describe("the watcher's reload of an opening tab whose read finds no file, with a closed page's copy of the file at its path", () => {
    let manager: FakeLockManager;
    let locks: PropertyDescriptor | undefined;

    beforeEach(() => {
      // The page below loads pumped, over a lock manager and a recovery registry of its own.
      stop();
      stop = () => {};
      locks = Object.getOwnPropertyDescriptor(globalThis.navigator, "locks");
      localStorage.removeItem("chan.docsync");
      manager = new FakeLockManager();
    });

    afterEach(() => {
      closePages();
      if (locks !== undefined) Object.defineProperty(globalThis.navigator, "locks", locks);
    });

    /// A replica copy under `id` of "hello\n" as the server holds it at version 1, with "X" typed at its start and not yet confirmed.
    function queuedCopy(id: string): ReplicaCopy {
      let r = loadReplica({
        workspaceWindow: true, draft: false, editableText: true, content: "hello\n", authorityEpoch: L1, authorityVersion: 1, mtimeNs: "2000", maxEditableBytes: 4_194_304,
      }, id);
      r = applyLocalTransaction(r, ChangeSet.of({ from: 0, insert: "X" }, "hello\n".length)).replica;
      return serializeForRecovery(r);
    }

    /// A page loaded pumped with an opening tab t1 of A and a closed page's copy of A, whose watcher's reload found no file: the claim of the copy waits for its grant, held back until the returned step lets it go.
    async function claimWaits(): Promise<{ p: Page; letGo: () => void }> {
      plantReplica({ path: A, id: "x", copy: queuedCopy("x"), lineage: [{ id: "x", upTo: 1 }] });
      const p = await openPage(manager, "b", { sync: true });
      p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: A, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" })]);
      await settlePage(p);
      let letGo!: () => void;
      p.faults.late = { names: (n) => n === "chan:copy:x", until: new Promise<void>((resolve) => (letGo = resolve)) };
      vi.spyOn(p.client.api, "readStream").mockRejectedValue(new p.client.ApiError(404, "not found"));
      p.tabs.scheduleMissingFileCheck("t1", A);
      await vi.advanceTimersByTimeAsync(150);
      await settlePage(p);
      expect(p.locks.requests.map((r) => r.name), "fixture: the claim asked for the copy's grant").toContain("chan:copy:x");
      return { p, letGo };
    }

    /// What tab t1 of `p` shows: whether it reads missing, the text of a hub bound for it, and the document sockets its page dialed.
    function after(p: Page) {
      const t = p.harness.readTab("t1")!;
      return { missing: t.fileMissing !== null, hub: p.tabDocs.hubFor("t1")?.text() ?? null, dials: p.sync!.docSockets.length };
    }

    test("its check answered while the copy's grant is held back, the grant coming after the claim's time bound: nothing is marked missing", async () => {
      const { p, letGo } = await claimWaits();
      p.tabs.cancelMissingFileCheck("t1");
      await vi.advanceTimersByTimeAsync(1_001);
      await settlePage(p);
      letGo();
      await settlePage(p);

      expect(after(p)).toEqual({ missing: false, hub: null, dials: 0 });
    });

    test("its check answered while the copy's grant is held back, the grant coming within the claim's time bound: no copy is bound, and nothing is marked missing", async () => {
      const { p, letGo } = await claimWaits();
      p.tabs.cancelMissingFileCheck("t1");
      letGo();
      await settlePage(p);

      expect(after(p)).toEqual({ missing: false, hub: null, dials: 0 });
    });

    test("its check standing, the grant coming after the claim's time bound: the tab is marked missing (control)", async () => {
      const { p, letGo } = await claimWaits();
      await vi.advanceTimersByTimeAsync(1_001);
      await settlePage(p);
      letGo();
      await settlePage(p);

      expect(after(p)).toEqual({ missing: true, hub: null, dials: 0 });
    });

    test("its check standing, the grant coming within the claim's time bound: the copy is bound, and its pump looks the file up (control)", async () => {
      const { p, letGo } = await claimWaits();
      letGo();
      await settlePage(p);

      expect(after(p)).toEqual({ missing: false, hub: "Xhello\n", dials: 1 });
    });
  });

  /// Every notification the page posts from here, first to last.
  function notices(): string[] {
    const posted: string[] = [];
    setNotifyHandler((msg) => posted.push(msg));
    return posted;
  }

  /// Every read the page sent of a file, the files route's and the reloads' alike, by path.
  const readsSent = () => [...checked, ...asked()];

  describe("the watcher's check of a tab whose workspace root is found gone while the check is under way", () => {
    /// The page's reconciliation of the workspace's root, as a reconnect asks for it, hears the server's coded word that the root is gone: every open tab is marked missing.
    async function rootFoundGone(): Promise<void> {
      vi.mocked(api.list).mockRejectedValueOnce(new ApiError(404, "workspace root is gone", { error: "workspace root is gone", code: "workspace_root_missing" }));
      await reconcileWorkspaceRootAvailability();
      await settle();
    }

    /// A tab with no unsaved text whose watcher's reload is out as the root is found gone.
    async function reloadOutAsRootGoes(): Promise<void> {
      place("a", A);
      watched("Removed", A);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(asked(), "fixture: the watcher's reload is out").toEqual([A]);
      await rootFoundGone();
      expect(shown("a"), "fixture: the root's word marked the tab missing").toEqual({ path: A, text: "hello\n", loading: false, missing: true });
    }

    test.each([
      ["other text", "other\n"],
      ["the tab's own text", "hello\n"],
    ] as const)("a tab with no unsaved text whose watcher's reload then finds the file with %s: the tab stays missing with its text, and its file is looked up once", async (_what, answered) => {
      await reloadOutAsRootGoes();
      reads[0]!.answer(answered);
      await settle();
      await longAfter();

      expect({ shown: shown("a"), saved: readTab("a")!.saved, asked: asked(), searched: searched(), unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "hello\n", loading: false, missing: true },
        saved: "hello\n",
        asked: [A],
        searched: ["a.md"],
        unchecked: false,
      });
    });

    test("a tab with no unsaved text whose watcher's reload then finds no file: the tab stays missing as the root's word left it, and its file is looked up once", async () => {
      await reloadOutAsRootGoes();
      reads[0]!.fail(notFound(A));
      await settle();
      await longAfter();

      expect({ shown: shown("a"), asked: asked(), searched: searched(), unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "hello\n", loading: false, missing: true },
        asked: [A],
        searched: ["a.md"],
        unchecked: false,
      });
    });

    test("a tab with no unsaved text whose watcher's reload then fails: no failure is said, the tab stays missing, and nothing more is reloaded", async () => {
      const posted = notices();
      await reloadOutAsRootGoes();
      reads[0]!.fail(diskOnFire());
      await settle();
      await longAfter();

      expect({ posted, shown: shown("a"), error: readTab("a")!.error, asked: asked(), searched: searched(), unchecked: unchecked() }).toEqual({
        posted: [],
        shown: { path: A, text: "hello\n", loading: false, missing: true },
        error: null,
        asked: [A],
        searched: ["a.md"],
        unchecked: false,
      });
    });

    test.each([
      ["holding unsaved text", "typed\n"],
      ["with no unsaved text", "hello\n"],
    ] as const)("a tab %s, the root found gone while the watcher's word waits: the check reads nothing, and the tab stays missing", async (_what, text) => {
      files.set(A, "hello\n");
      place("a", A, "hello\n", { content: text });
      watched("Removed", A);
      await vi.advanceTimersByTimeAsync(50);
      await rootFoundGone();
      await vi.advanceTimersByTimeAsync(100);
      await settle();
      reads[0]?.answer("hello\n");
      await settle();
      await longAfter();

      expect({ shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
        shown: { path: A, text, loading: false, missing: true },
        read: [],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text whose editor holds input, the root found gone while the watcher's word waits: the check commits none of that input, reads nothing, and the tab stays missing (control)", async () => {
      files.set(A, "hello\n");
      placeTyped();
      let committed = 0;
      const unregister = registerPendingEditFlush("a", { send: () => { committed += 1; }, hold: () => false });
      try {
        watched("Removed", A);
        await vi.advanceTimersByTimeAsync(50);
        await rootFoundGone();
        await vi.advanceTimersByTimeAsync(100);
        await settle();
      } finally {
        unregister();
      }
      await longAfter();

      expect({ committed, shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
        committed: 0,
        shown: { path: A, text: "typed\n", loading: false, missing: true },
        read: [],
        unchecked: false,
      });
    });

    test("a tab with no unsaved text whose watcher's reload then finds no file, the root's lookup having found one place for the file: that place stays offered, and its file is looked up once (control)", async () => {
      vi.mocked(api.search).mockResolvedValue([{ path: "archive/a.md", is_dir: false, mtime: null, size: 0 }]);
      await reloadOutAsRootGoes();
      const found = readTab("a")!.fileMissing?.suggestedPath ?? null;
      reads[0]!.fail(notFound(A));
      await settle();
      await longAfter();

      expect({ found, offered: readTab("a")!.fileMissing?.suggestedPath ?? null, shown: shown("a"), searched: searched(), unchecked: unchecked() }).toEqual({
        found: "archive/a.md",
        offered: "archive/a.md",
        shown: { path: A, text: "hello\n", loading: false, missing: true },
        searched: ["a.md"],
        unchecked: false,
      });
    });

    test.each([
      ["other text", "other\n"],
      ["the tab's own text", "hello\n"],
    ] as const)("a tab with no unsaved text, the root found gone before the watcher's word, whose reload then finds the file with %s: the tab is no longer missing, and keeps its text (control)", async (_what, answered) => {
      place("a", A);
      await rootFoundGone();
      watched("Removed", A);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      reads[0]!.answer(answered);
      await settle();
      await longAfter();

      expect({ shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "hello\n", loading: false, missing: false },
        asked: [A],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text, the root found gone before the watcher's word, whose read then finds the file: the tab is no longer missing, and keeps its text (control)", async () => {
      files.set(A, "hello\n");
      placeTyped();
      await rootFoundGone();
      watched("Removed", A);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      await longAfter();

      expect({ shown: shown("a"), checked, searched: searched(), unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "typed\n", loading: false, missing: false },
        checked: [A],
        searched: ["a.md"],
        unchecked: false,
      });
    });

    describe("a tab holding unsaved text whose Save here is asked while the watcher's read is out", () => {
      /// A tab holding unsaved text whose watcher's read is held as the root is found gone, and whose Save here then reads its path, that read held too: the two reads, the Save here's end, and the count of writes the page sent, each refused.
      async function saveHereAsWatcherReads() {
        placeTyped();
        const watcher = holdCheck();
        watched("Removed", A);
        await vi.advanceTimersByTimeAsync(150);
        await settle();
        expect(checked, "fixture: the watcher's read is out").toEqual([A]);
        await rootFoundGone();
        expect({ missingAt: missingAt(), searched: searched() }, "fixture: the root's word marked the tab missing and looked its file up").toEqual({ missingAt: A, searched: ["a.md"] });
        const write = vi.spyOn(api, "write").mockRejectedValue(new ApiError(500, "write refused"));
        const own = holdCheck();
        const saving = saveMissingTabHere("a");
        await settle();
        expect(checked, "fixture: the Save here's read is out").toEqual([A, A]);
        return { watcher, own, saving, writes: () => write.mock.calls.length };
      }

      test("the watcher's read then finding no file, and the Save here's read no file either: the Save here sends its write, the tab stays missing, and its file is looked up once", async () => {
        const { watcher, own, saving, writes } = await saveHereAsWatcherReads();
        watcher.fail(notFound(A));
        await settle();
        own.fail(notFound(A));
        await saving;
        await settle();
        await longAfter();

        expect({ writes: writes(), searched: searched(), shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
          writes: 1,
          searched: ["a.md"],
          shown: { path: A, text: "typed\n", loading: false, missing: true },
          checked: [A, A],
          unchecked: false,
        });
      });

      test.each([
        ["finding the file", (r: ReturnType<typeof holdCheck>) => r.found()],
        ["failing", (r: ReturnType<typeof holdCheck>) => r.fail(diskOnFire())],
      ] as const)("the watcher's read then %s, and the Save here's read no file: the Save here sends its write, the tab stays missing, and its file is looked up once (control)", async (_what, answer) => {
        const { watcher, own, saving, writes } = await saveHereAsWatcherReads();
        answer(watcher);
        await settle();
        own.fail(notFound(A));
        await saving;
        await settle();
        await longAfter();

        expect({ writes: writes(), searched: searched(), shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
          writes: 1,
          searched: ["a.md"],
          shown: { path: A, text: "typed\n", loading: false, missing: true },
          checked: [A, A],
          unchecked: false,
        });
      });

      test("the Save here's read finding no file and its write sent before the watcher's read then finds no file: the tab stays missing, and its file is looked up once", async () => {
        const { watcher, own, saving, writes } = await saveHereAsWatcherReads();
        own.fail(notFound(A));
        await saving;
        await settle();
        const sent = writes();
        watcher.fail(notFound(A));
        await settle();
        await longAfter();

        expect({ sent, writes: writes(), searched: searched(), shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
          sent: 1,
          writes: 1,
          searched: ["a.md"],
          shown: { path: A, text: "typed\n", loading: false, missing: true },
          checked: [A, A],
          unchecked: false,
        });
      });

      test("the Save here's read finding no file and its write sent before the watcher's read then finds the file: the tab stays missing, and its file is looked up once (control)", async () => {
        const { watcher, own, saving, writes } = await saveHereAsWatcherReads();
        own.fail(notFound(A));
        await saving;
        await settle();
        const sent = writes();
        watcher.found();
        await settle();
        await longAfter();

        expect({ sent, writes: writes(), searched: searched(), shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
          sent: 1,
          writes: 1,
          searched: ["a.md"],
          shown: { path: A, text: "typed\n", loading: false, missing: true },
          checked: [A, A],
          unchecked: false,
        });
      });
    });

    describe("a tab whose load is reading as the root is found gone", () => {
      /// The signal the page's first read of a whole file was sent with.
      const firstReadSignal = () => vi.mocked(api.readStream).mock.calls[0]![1]!.signal!;

      test.each([
        ["a first open, the open then finding the file", async () => ({ id: await open(A), done: Promise.resolve() }), "valid\n"],
        ["a Reload of a tab with no unsaved text, the Reload then finding the file with the tab's text", async () => {
          place("a", A);
          const done = reloadTabFromDisk("a");
          await settle();
          return { id: "a", done };
        }, "hello\n"],
      ] as const)("%s, the watcher then saying the file was removed: the load reads on, nothing more is read, and what the load read installs", async (_what, begin, text) => {
        const { id, done } = await begin();
        expect(asked(), "fixture: the load is reading").toEqual([A]);
        await rootFoundGone();
        expect(shown(id), "fixture: the root's word marked the tab missing, and it no longer reads as loading").toMatchObject({ loading: false, missing: true });
        watched("Removed", A);
        await vi.advanceTimersByTimeAsync(150);
        await settle();
        const during = { cut: firstReadSignal().aborted, asked: asked() };
        reads[0]!.answer(text);
        await done;
        await settle();
        await longAfter();

        expect({ during, shown: shown(id), saved: readTab(id)!.saved, token: readTab(id)!.savedMtimeNs, asked: asked(), unchecked: holdsUncheckedFileText(readTab(id)!) }).toEqual({
          during: { cut: false, asked: [A] },
          shown: { path: A, text, loading: false, missing: false },
          saved: text,
          token: "2000000000",
          asked: [A],
          unchecked: false,
        });
      });

      /// The root comes back once it was found gone under a Reload that still reads: the tab's Save here finds its file, so the tab is no longer missing, and the write it then sends is refused.
      async function saveHereFindsTheFile(): Promise<void> {
        await rootFoundGone();
        expect(shown("a"), "fixture: the root's word marked the tab missing, and it no longer reads as loading").toMatchObject({ loading: false, missing: true });
        files.set(A, "hello\n");
        vi.spyOn(api, "write").mockRejectedValue(new ApiError(500, "write refused"));
        await saveMissingTabHere("a");
        await settle();
        expect(shown("a"), "fixture: the Save here found the file").toEqual({ path: A, text: "hello\n", loading: false, missing: false });
      }

      test("a Reload of a tab with no unsaved text, the root back and found by the tab's Save here, and a refused attach then asking about the file: the check waits the Reload out and reads nothing, and the Reload's text installs", async () => {
        place("a", A);
        const reload = reloadTabFromDisk("a");
        await settle();
        await saveHereFindsTheFile();
        checkFileAfterRefusedAttach("a", A);
        await settle();
        const during = { checked: [...checked], unchecked: unchecked() };
        reads[0]!.answer("fresh\n");
        await reload;
        await settle();
        await longAfter();

        expect({ during, shown: shown("a"), checked, asked: asked(), unchecked: unchecked() }).toEqual({
          during: { checked: [A], unchecked: true },
          shown: { path: A, text: "fresh\n", loading: false, missing: false },
          checked: [A],
          asked: [A],
          unchecked: false,
        });
      });

      test("a Reload that superseded the watcher's reload of a tab with no unsaved text, the root back and found by the tab's Save here, the check's wait to ask again then running out: the check waits the Reload out and reads nothing, and the Reload's text installs", async () => {
        place("a", A);
        watched("Removed", A);
        await vi.advanceTimersByTimeAsync(150);
        await settle();
        expect(asked(), "fixture: the watcher's reload is out").toEqual([A]);
        const reload = reloadTabFromDisk("a");
        await settle();
        reads[0]!.fail(notFound(A));
        await settle();
        await saveHereFindsTheFile();
        // The check's first wait to ask again.
        await vi.advanceTimersByTimeAsync(1_000);
        await settle();
        const during = { read: readsSent(), unchecked: unchecked() };
        reads[1]!.answer("fresh\n");
        await reload;
        await settle();
        await longAfter();

        expect({ during, shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
          during: { read: [A, A, A], unchecked: true },
          shown: { path: A, text: "fresh\n", loading: false, missing: false },
          read: [A, A, A],
          unchecked: false,
        });
      });
    });
  });

  describe("the watcher's check of a drawing whose live session connects while the check is under way", () => {
    const D = "notes/a.excalidraw";
    /// The drawing's session says its state, as the session's own status callback does.
    const session = (state: "connecting" | "attached") => setTabDocState(readTab("a")!, { state, peers: 0 });

    test("a drawing holding unsaved text whose session connects while the watcher's word waits: nothing is read, the check commits none of its editor's input, the tab is not marked missing, and the check ends once the session is attached", async () => {
      place("a", D, "hello\n", { content: "typed\n" });
      let committed = 0;
      const unregister = registerPendingEditFlush("a", { send: () => { committed += 1; }, hold: () => false });
      try {
        watched("Removed", D);
        await vi.advanceTimersByTimeAsync(50);
        session("connecting");
        await vi.advanceTimersByTimeAsync(100);
        await settle();
      } finally {
        unregister();
      }
      const connecting = { read: readsSent(), committed, unchecked: unchecked() };
      session("attached");
      await settle();
      await longAfter();

      expect({ connecting, shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
        connecting: { read: [], committed: 0, unchecked: true },
        shown: { path: D, text: "typed\n", loading: false, missing: false },
        read: [],
        unchecked: false,
      });
    });

    test("a drawing holding unsaved text whose session connects as the watcher's check commits its editor's input: nothing is read, the tab is not marked missing, and the check ends once the session is attached", async () => {
      place("a", D, "hello\n", { content: "typed\n" });
      const unregister = registerPendingEditFlush("a", { send: () => session("connecting"), hold: () => false });
      try {
        watched("Removed", D);
        await vi.advanceTimersByTimeAsync(150);
        await settle();
      } finally {
        unregister();
      }
      const connecting = { read: readsSent(), unchecked: unchecked() };
      session("attached");
      await settle();
      await longAfter();

      expect({ connecting, shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
        connecting: { read: [], unchecked: true },
        shown: { path: D, text: "typed\n", loading: false, missing: false },
        read: [],
        unchecked: false,
      });
    });

    test("a drawing holding unsaved text whose session connects while the watcher's read is out, the read then finding no file: the tab is not marked missing, nothing more is read, and the check ends once the session is attached", async () => {
      place("a", D, "hello\n", { content: "typed\n" });
      const read = holdCheck();
      watched("Removed", D);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(checked, "fixture: the watcher's read is out").toEqual([D]);
      session("connecting");
      read.fail(notFound(D));
      await settle();
      const connecting = unchecked();
      session("attached");
      await settle();
      await longAfter();

      expect({ connecting, shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
        connecting: true,
        shown: { path: D, text: "typed\n", loading: false, missing: false },
        read: [D],
        unchecked: false,
      });
    });

    test.each([
      ["finding other text", (r: Read) => r.answer("other\n")],
      ["finding no file", (r: Read) => r.fail(notFound(D))],
      ["failing", (r: Read) => r.fail(diskOnFire())],
    ] as const)("a drawing with no unsaved text whose session connects while the watcher's reload reads, the reload then %s: the tab keeps its text, is not marked missing and says nothing, nothing more is read, and the check ends once the session is attached", async (_what, answer) => {
      const posted = notices();
      place("a", D);
      watched("Removed", D);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(asked(), "fixture: the watcher's reload is out").toEqual([D]);
      session("connecting");
      answer(reads[0]!);
      await settle();
      const connecting = unchecked();
      session("attached");
      await settle();
      await longAfter();

      expect({ connecting, posted, shown: shown("a"), saved: readTab("a")!.saved, read: readsSent(), unchecked: unchecked() }).toEqual({
        connecting: true,
        posted: [],
        shown: { path: D, text: "hello\n", loading: false, missing: false },
        saved: "hello\n",
        read: [D],
        unchecked: false,
      });
    });
  });

  describe("the watcher's reload of a tab with no unsaved text, overtaken while it read", () => {
    test("by the watcher's word heard again, the reload then finding no file: the later word's own reload decides, and its 404 marks the tab missing (control)", async () => {
      place("a", A);
      await removedHeard(A);
      watched("Removed", A);
      reads[0]!.fail(notFound(A));
      await settle();
      const between = shown("a");
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      reads[1]?.fail(notFound(A));
      await settle();
      await longAfter();

      expect({ between, shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
        between: { path: A, text: "hello\n", loading: false, missing: false },
        shown: { path: A, text: "hello\n", loading: false, missing: true },
        asked: [A, A],
        unchecked: false,
      });
    });

    test("by a Reload that then finds no file: the check ends as its wait to ask again runs out, with no wait of the watcher's armed after it (control)", async () => {
      place("a", A);
      await removedHeard(A);
      const reload = reloadTabFromDisk("a");
      await settle();
      reads[0]!.fail(notFound(A));
      await settle();
      reads[1]!.fail(notFound(A));
      await reload;
      await settle();
      const armed = vi.getTimerCount();
      await vi.advanceTimersByTimeAsync(1_000);
      await settle();
      const ended = armed - vi.getTimerCount();
      await longAfter();

      expect({ ended, shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
        ended: 1,
        shown: { path: A, text: "hello\n", loading: false, missing: true },
        asked: [A, A],
        unchecked: false,
      });
    });
  });

  describe("the watcher's reload of a tab with no unsaved text that fails once its file was said to be created", () => {
    test("a tab showing its file: it keeps its text and the changed-on-disk banner, no failure is said, and nothing more is reloaded", async () => {
      const posted = notices();
      place("a", A);
      watched("Removed", A);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(asked(), "fixture: the watcher's reload is out").toEqual([A]);
      watched("Created", A);
      reads[0]!.fail(diskOnFire());
      await settle();
      await longAfter();

      expect({ posted, shown: shown("a"), banner: readTab("a")!.externalChange, error: readTab("a")!.error, asked: asked(), unchecked: unchecked() }).toEqual({
        posted: [],
        shown: { path: A, text: "hello\n", loading: false, missing: false },
        banner: true,
        error: null,
        asked: [A],
        unchecked: false,
      });
    });

    test("a tab that never loaded: the tab shows the reload's failure in place of its text (control)", async () => {
      place("a", A, "", { savedMtime: null, savedMtimeNs: null });
      watched("Removed", A);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(asked(), "fixture: the watcher's reload is out").toEqual([A]);
      watched("Created", A);
      reads[0]!.fail(diskOnFire());
      await settle();
      await longAfter();

      expect({ shown: shown("a"), error: readTab("a")!.error, asked: asked() }).toEqual({
        shown: { path: A, text: "", loading: false, missing: false },
        error: "disk on fire",
        asked: [A],
      });
    });
  });

  describe("the watcher's check of a tab with no unsaved text whose load is reading as the check would reload it", () => {
    const uncheckedOf = (id: string) => holdsUncheckedFileText(readTab(id)!);

    /// A first open of `A` whose read is out as the watcher's word that the file was removed runs out: the id of the opening tab.
    async function openReadingAsWordRunsOut(): Promise<string> {
      const id = await open(A);
      watched("Removed", A);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      return id;
    }

    test("a first open, the open then finding the file: nothing more is read, and the tab shows the file's text", async () => {
      const id = await openReadingAsWordRunsOut();
      const during = asked();
      reads[0]!.answer("valid\n");
      await settle();
      reads[1]?.fail(diskOnFire());
      await settle();
      await longAfter();

      expect({ during, shown: shown(id), saved: readTab(id)!.saved, asked: asked(), unchecked: uncheckedOf(id) }).toEqual({
        during: [A],
        shown: { path: A, text: "valid\n", loading: false, missing: false },
        saved: "valid\n",
        asked: [A],
        unchecked: false,
      });
    });

    test("a first open, the open then finding no file: the tab is marked missing, and nothing more is read", async () => {
      const id = await openReadingAsWordRunsOut();
      const during = asked();
      reads[0]!.fail(notFound(A));
      await settle();
      reads[1]?.fail(notFound(A));
      await settle();
      await longAfter();

      expect({ during, shown: shown(id), asked: asked() }).toEqual({
        during: [A],
        shown: { path: A, text: "", loading: false, missing: true },
        asked: [A],
      });
    });

    /// A tab with no unsaved text whose watcher's reload said nothing, and a Reload asked for once the wait to ask again ran out, inside the watcher's wait before it reloads again: the Reload, `reads[1]`, is still out as that wait runs out.
    async function reloadReadingAsWordRunsOutAgain(): Promise<{ reload: Promise<void>; during: { asked: string[]; unchecked: boolean } }> {
      place("a", A);
      await removedHeard(A);
      reads[0]!.fail(diskOnFire());
      await settle();
      await vi.advanceTimersByTimeAsync(1_050);
      await settle();
      const reload = reloadTabFromDisk("a");
      await settle();
      // Past the end of the watcher's wait before it reloads again.
      await vi.advanceTimersByTimeAsync(100);
      await settle();
      return { reload, during: { asked: asked(), unchecked: unchecked() } };
    }

    test("a Reload asked for as the watcher's reload asked again waits, the Reload then installing: nothing more is reloaded, and the tab keeps what the Reload installed", async () => {
      const { reload, during } = await reloadReadingAsWordRunsOutAgain();
      reads[1]!.answer("fresh\n");
      await reload;
      await settle();
      reads[2]?.answer("replaced\n");
      await settle();
      await longAfter();

      expect({ during, shown: shown("a"), saved: readTab("a")!.saved, asked: asked(), unchecked: unchecked() }).toEqual({
        during: { asked: [A, A], unchecked: true },
        shown: { path: A, text: "fresh\n", loading: false, missing: false },
        saved: "fresh\n",
        asked: [A, A],
        unchecked: false,
      });
    });

    test("a Reload asked for as the watcher's reload asked again waits, the Reload then failing: the check reloads once its next wait runs out, and that reload's 404 marks the tab missing", async () => {
      const { reload, during } = await reloadReadingAsWordRunsOutAgain();
      reads[1]!.fail(diskOnFire());
      await reload;
      await settle();
      const failed = { asked: asked(), unchecked: unchecked() };
      // The wait that waited the Reload out, twice the first, then the watcher's wait before it reloads.
      await vi.advanceTimersByTimeAsync(2_150);
      await settle();
      reads[2]?.fail(notFound(A));
      await settle();
      await longAfter();

      expect({ during, failed, shown: shown("a"), asked: asked(), unchecked: unchecked() }).toEqual({
        during: { asked: [A, A], unchecked: true },
        failed: { asked: [A, A], unchecked: true },
        shown: { path: A, text: "hello\n", loading: false, missing: true },
        asked: [A, A, A],
        unchecked: false,
      });
    });
  });

  describe("the watcher's word that a tab's file was removed, the tab moved by the page while the word waits", () => {
    test("a tab whose editor holds input at the path the move took it to: the word's wait commits none of that input, and nothing is read", async () => {
      place("a", A);
      watched("Removed", A);
      await vi.advanceTimersByTimeAsync(50);
      await moveAnswered(A, B);
      expect(shown("a")?.path, "fixture: the move took the tab to its new path").toBe(B);
      let committed = 0;
      const unregister = registerPendingEditFlush("a", {
        send: () => {
          committed += 1;
          setTabContentByPerson(readTab("a")!, "typed\n");
        },
        hold: () => false,
      });
      try {
        // Past the end of the word's wait.
        await vi.advanceTimersByTimeAsync(100);
        await settle();
      } finally {
        unregister();
      }
      await longAfter();

      expect({ committed, shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
        committed: 0,
        shown: { path: B, text: "hello\n", loading: false, missing: false },
        read: [],
        unchecked: false,
      });
    });
  });

  describe("the watcher's check of a tab told by another word that its file is gone between two steps of the check", () => {
    test.each([
      ["holding unsaved text", "typed\n"],
      ["with no unsaved text", "hello\n"],
    ] as const)("a tab %s told that its file is gone as the check commits its editor's input: nothing is read, the tab stays missing, and its file is looked up once", async (_what, text) => {
      files.set(A, "hello\n");
      place("a", A, "hello\n", { content: text });
      const unregister = registerPendingEditFlush("a", { send: () => markTabFileMissing("a"), hold: () => false });
      try {
        watched("Removed", A);
        await vi.advanceTimersByTimeAsync(150);
        await settle();
      } finally {
        unregister();
      }
      reads[0]?.answer("hello\n");
      await settle();
      await longAfter();

      expect({ shown: shown("a"), read: readsSent(), searched: searched(), unchecked: unchecked() }).toEqual({
        shown: { path: A, text, loading: false, missing: true },
        read: [],
        searched: ["a.md"],
        unchecked: false,
      });
    });

    test("a tab with no unsaved text whose watcher's reload finds no file, told again that its file is gone before the check takes the reload's end: its file is looked up once, for the later word", async () => {
      place("a", A);
      watched("Removed", A);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(asked(), "fixture: the watcher's reload is out").toEqual([A]);
      reads[0]!.fail(notFound(A));
      // Turn by turn until the reload's own mark is set: the check has not taken the reload's end yet.
      for (let turn = 0; turn < 100 && readTab("a")!.fileMissing === null; turn += 1) await Promise.resolve();
      expect({ missing: shown("a")!.missing, searched: searched() }, "fixture: the reload marked the tab missing, and nothing is looked up yet").toEqual({ missing: true, searched: [] });
      markTabFileMissing("a");
      await settle();
      await longAfter();

      expect({ shown: shown("a"), searched: searched(), asked: asked(), unchecked: unchecked() }).toEqual({
        shown: { path: A, text: "hello\n", loading: false, missing: true },
        searched: ["a.md"],
        asked: [A],
        unchecked: false,
      });
    });
  });

  describe("the watcher's check of a drawing whose degraded session attaches while the check is under way", () => {
    const D = "notes/a.excalidraw";
    /// The drawing's session says its state, or lets go of the tab (null), as the session's own status callback and its release do.
    const session = (state: "degraded" | "connecting" | "reconnecting" | "attached" | null) => setTabDocState(readTab("a")!, state === null ? null : { state, peers: 0 });

    afterEach(async () => {
      // A load a case left reading ends here, so it holds no controller of tab "a" into the next case.
      for (const r of reads) r.fail(new ApiError(500, "case over"));
      await settle();
    });

    test("a drawing holding unsaved text whose session attaches while the watcher's read is out, the read then finding the file: the tab's text is checked, and the session letting go asks nothing more", async () => {
      place("a", D, "hello\n", { content: "typed\n" });
      session("degraded");
      const read = holdCheck();
      watched("Removed", D);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(checked, "fixture: the watcher's read is out").toEqual([D]);
      session("attached");
      read.found();
      await settle();
      const attached = unchecked();
      session(null);
      await settle();
      await longAfter();

      expect({ attached, shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
        attached: false,
        shown: { path: D, text: "typed\n", loading: false, missing: false },
        read: [D],
        unchecked: false,
      });
    });

    test("a drawing holding unsaved text whose session attaches after the watcher's read found the file: the tab's text is checked, and the session letting go asks nothing more (control)", async () => {
      place("a", D, "hello\n", { content: "typed\n" });
      session("degraded");
      const read = holdCheck();
      watched("Removed", D);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(checked, "fixture: the watcher's read is out").toEqual([D]);
      read.found();
      await settle();
      session("attached");
      await settle();
      const attached = unchecked();
      session(null);
      await settle();
      await longAfter();

      expect({ attached, shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
        attached: false,
        shown: { path: D, text: "typed\n", loading: false, missing: false },
        read: [D],
        unchecked: false,
      });
    });

    test("a drawing holding unsaved text whose session attaches while the watcher's word waits: nothing is read, the tab's text is checked from the attachment on, and the session letting go asks nothing more", async () => {
      place("a", D, "hello\n", { content: "typed\n" });
      session("degraded");
      watched("Removed", D);
      await vi.advanceTimersByTimeAsync(50);
      session("attached");
      const attached = unchecked();
      await vi.advanceTimersByTimeAsync(100);
      await settle();
      const waited = { read: readsSent(), unchecked: unchecked() };
      session(null);
      await settle();
      await longAfter();

      expect({ attached, waited, shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
        attached: false,
        waited: { read: [], unchecked: false },
        shown: { path: D, text: "typed\n", loading: false, missing: false },
        read: [],
        unchecked: false,
      });
    });

    test("a drawing holding unsaved text whose session attaches and then lets go while the watcher's read is out, the read then finding no file: the tab is not marked missing, its file is not looked up, and its text is checked", async () => {
      place("a", D, "hello\n", { content: "typed\n" });
      session("degraded");
      const read = holdCheck();
      watched("Removed", D);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(checked, "fixture: the watcher's read is out").toEqual([D]);
      session("attached");
      session(null);
      read.fail(notFound(D));
      await settle();
      await longAfter();

      expect({ shown: shown("a"), read: readsSent(), searched: searched(), unchecked: unchecked() }).toEqual({
        shown: { path: D, text: "typed\n", loading: false, missing: false },
        read: [D],
        searched: [],
        unchecked: false,
      });
    });

    test.each([
      ["finding other text", (r: Read) => r.answer("other\n")],
      ["finding no file", (r: Read) => r.fail(notFound(D))],
      ["failing", (r: Read) => r.fail(diskOnFire())],
    ] as const)("a drawing with no unsaved text whose session attaches while the watcher's reload reads, the reload then %s: the tab keeps its text, is not marked missing and says nothing, its text is checked, and the session letting go asks nothing more", async (_what, answer) => {
      const posted = notices();
      place("a", D);
      session("degraded");
      watched("Removed", D);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(asked(), "fixture: the watcher's reload is out").toEqual([D]);
      session("attached");
      answer(reads[0]!);
      await settle();
      const attached = unchecked();
      session(null);
      await settle();
      await longAfter();

      expect({ attached, posted, shown: shown("a"), saved: readTab("a")!.saved, read: readsSent(), unchecked: unchecked() }).toEqual({
        attached: false,
        posted: [],
        shown: { path: D, text: "hello\n", loading: false, missing: false },
        saved: "hello\n",
        read: [D],
        unchecked: false,
      });
    });

    test("a drawing holding unsaved text whose session attached after the watcher's word, the watcher then saying again that the file was removed: that word waits for the session, and comes back to the files route once the session lets go with no answer, whose read marks the tab missing (control)", async () => {
      place("a", D, "hello\n", { content: "typed\n" });
      session("degraded");
      watched("Removed", D);
      await vi.advanceTimersByTimeAsync(50);
      session("attached");
      await vi.advanceTimersByTimeAsync(100);
      await settle();
      watched("Removed", D);
      await settle();
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      const held = { read: readsSent(), unchecked: unchecked() };
      session(null);
      await settle();
      await longAfter();

      expect({ held, shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
        held: { read: [], unchecked: true },
        shown: { path: D, text: "typed\n", loading: false, missing: true },
        read: [D],
        unchecked: false,
      });
    });

    test("a drawing holding unsaved text whose session connects while the watcher's read is out, the read then finding the file, and the session then letting go with no answer: the word comes back to the files route, whose read marks the tab missing (control)", async () => {
      place("a", D, "hello\n", { content: "typed\n" });
      const read = holdCheck();
      watched("Removed", D);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(checked, "fixture: the watcher's read is out").toEqual([D]);
      session("connecting");
      read.found();
      await settle();
      const connecting = unchecked();
      session(null);
      await settle();
      await longAfter();

      expect({ connecting, shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
        connecting: true,
        shown: { path: D, text: "typed\n", loading: false, missing: true },
        read: [D, D],
        unchecked: false,
      });
    });

    test("a tab holding unsaved text whose watcher's check said nothing, its live session connecting as the check asks again, the tab then told its file is gone and given its own text back by a Reload while the session reconnects: its text is not held unchecked (control)", async () => {
      placeTyped();
      everyCheckFails(diskOnFire);
      scheduleMissingFileCheck("a", A);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      session("connecting");
      await vi.advanceTimersByTimeAsync(1_000);
      await settle();
      const passed = unchecked();
      markTabFileMissing("a");
      session("reconnecting");
      void reloadTabFromDisk("a");
      await settle();
      expect(asked(), "fixture: the Reload's read is out").toEqual([A]);
      reads[0]!.answer("typed\n");
      await settle();

      expect({ passed, shown: shown("a"), checked, unchecked: unchecked() }).toEqual({
        passed: true,
        shown: { path: A, text: "typed\n", loading: false, missing: false },
        checked: [A],
        unchecked: false,
      });
    });

    test("a drawing holding unsaved text whose move's end asks about its file while its session is degraded, the session attaching while that read is out, the read saying nothing: the move's check stands, and asks again once its wait runs out, whose read ends it (control)", async () => {
      place("a", D, "hello\n", { content: "typed\n" });
      session("degraded");
      const read = holdCheck();
      await moveWithNoAnswer();
      expect(checked, "fixture: the move's end's read is out").toEqual([D]);
      session("attached");
      files.set(D, "hello\n");
      read.fail(diskOnFire());
      await settle();
      const attached = unchecked();
      await longAfter();

      expect({ attached, shown: shown("a"), read: readsSent(), unchecked: unchecked() }).toEqual({
        attached: true,
        shown: { path: D, text: "typed\n", loading: false, missing: false },
        read: [D, D],
        unchecked: false,
      });
    });
  });

  describe("the watcher's reload of a tab whose first open failed, its check answered while the reload reads", () => {
    afterEach(async () => {
      // A load a case left reading ends here, so it holds no controller of its tab into the next case.
      for (const r of reads) r.fail(new ApiError(500, "case over"));
      await settle();
    });

    /// Opens `path` in a tab whose first read fails, then lets the watcher's word that the file was removed run out: the id of the tab, its reload out.
    async function failedOpenReloading(path: string): Promise<string> {
      const id = await open(path);
      reads[0]!.fail(diskOnFire());
      await settle();
      expect(readTab(id)!.error, "fixture: the first open failed").toBe("disk on fire");
      scheduleMissingFileCheck(id, path);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(asked(), "fixture: the watcher's reload is out").toEqual([path, path]);
      return id;
    }

    test.each([
      ["finding the file", (r: Read) => r.answer("hello\n")],
      ["finding no file", (r: Read) => r.fail(notFound(A))],
    ] as const)("the word that the file is back, the reload then %s: the tab shows its first open's failure again, with no text, and is not marked missing", async (_what, answer) => {
      const id = await failedOpenReloading(A);
      watched("Created", A);
      answer(reads[1]!);
      await settle();
      await longAfter();

      expect({ shown: shown(id), error: readTab(id)!.error, asked: asked() }).toEqual({
        shown: { path: A, text: "", loading: false, missing: false },
        error: "disk on fire",
        asked: [A, A],
      });
    });

    test("a Reload asked for once the word that the file is back ended the check, the watcher's reload then finding the file: the Reload reads on with no error shown, and installs the file's text (control)", async () => {
      const id = await failedOpenReloading(A);
      watched("Created", A);
      void reloadTabFromDisk(id);
      await settle();
      expect(asked(), "fixture: the Reload's read is out").toEqual([A, A, A]);
      reads[1]!.answer("old\n");
      await settle();
      const reading = { loading: readTab(id)!.loading, error: readTab(id)!.error };
      reads[2]!.answer("hello\n");
      await settle();
      await longAfter();

      expect({ reading, shown: shown(id), error: readTab(id)!.error }).toEqual({
        reading: { loading: true, error: null },
        shown: { path: A, text: "hello\n", loading: false, missing: false },
        error: null,
      });
    });

    test("a drawing with no unsaved text saved while the watcher's reload read, whose session connects as that reload finds the file and then lets go with no answer, the word's next reload then ended by the word that the file is back and finding no file: the save's word that the file is still loading ends with that read, and the tab keeps its text (control)", async () => {
      const D = "notes/a.excalidraw";
      place("a", D);
      watched("Removed", D);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      await saveTab(readTab("a")!);
      setTabDocState(readTab("a")!, { state: "connecting", peers: 0 });
      reads[0]!.answer("hello\n");
      await settle();
      setTabDocState(readTab("a")!, null);
      await vi.advanceTimersByTimeAsync(150);
      await settle();
      expect(asked(), "fixture: the word's next reload is out").toEqual([D, D]);
      watched("Created", D);
      reads[1]!.fail(notFound(D));
      await settle();
      await longAfter();

      expect({ shown: shown("a"), error: readTab("a")!.error, asked: asked() }).toEqual({
        shown: { path: D, text: "hello\n", loading: false, missing: false },
        error: null,
        asked: [D, D],
      });
    });

    test("a draft whose first open failed, its reload ended by the word that its file is back and then finding the file: its close keeps the draft's file, as a failed read's close does", async () => {
      const discard = vi.spyOn(api, "discardDraft").mockResolvedValue(undefined);
      const inspect = vi.spyOn(api, "inspectDraft").mockResolvedValue({ path: DRAFT, name: "untitled-9", file_count: 1, dir_count: 0, total_size: 0, has_attachments: false });
      const id = await failedOpenReloading(DRAFT);
      cancelMissingFileCheck(id);
      reads[1]!.answer("words\n");
      await settle();
      const before = readTab(id)!.error;
      const close = closeTab(PANE, id);
      await settle();
      // A close that asks waits on the dialog: it is answered here, so the case ends either way.
      const dialog = draftCloseState.open;
      if (dialog) resolveDraftClose("cancel");
      await close;
      await settle();

      expect({ before, dialog, open: readTab(id) !== undefined, discarded: discard.mock.calls.length, inspected: inspect.mock.calls.length }).toEqual({
        before: "disk on fire",
        dialog: false,
        open: false,
        discarded: 0,
        inspected: 0,
      });
    });
  });
});
