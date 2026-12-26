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

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

import "./docSyncReplica.svelte";
import { installRecovery } from "../__tests__/recoveryStorage";
import { answer, installDocSockets, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import type { FileResponse, MoveResponse, TransferResponse } from "../api/types";
import { readCaret, recordCaret } from "./caretIndex";
import { setNotifyHandler } from "./notify.svelte";
import { fileOps } from "./store.svelte";
import { pumpBindingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  cancelMissingFileCheck,
  checkFileAfterRefusedAttach,
  clearRecentlyClosedTabsForTest,
  closeTab,
  forgetFileChecksForTests,
  holdsUncheckedFileText,
  layout,
  openFileTabs,
  openInPane,
  registerPendingEditFlush,
  rekeyTabsForRename,
  reloadTabFromDisk,
  scheduleMissingFileCheck,
  setTabCaret,
  setTabContentByPerson,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const PANE = "pane-test";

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
    await vi.advanceTimersByTimeAsync(1_900);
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

    test("a check that met a loading tab and waited on with an earlier check asks again once the load is over, after waits that go on doubling (control)", async () => {
      place("a", A);
      everyCheckFails(diskOnFire);
      // The first move's end asks, and its read says nothing: it waits 1 s.
      await moveWithNoAnswer();
      const reload = reloadTabFromDisk("a");
      await settle();
      // A second move's end meets the tab loading and waits on with the first check: 2 s.
      await moveWithNoAnswer();
      reads[0]!.fail(diskOnFire());
      await reload;
      await settle();
      expect({ checked, loading: readTab("a")!.loading }, "fixture: the Reload failed, and the files route was read once").toEqual({ checked: [A], loading: false });
      const seen = await readsAt([1_999, 2_001, 5_999, 6_001], () => checked.length);
      forgetFileChecksForTests();

      expect(seen).toEqual([1, 2, 2, 3]);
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
});
