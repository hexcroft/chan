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
  clearRecentlyClosedTabsForTest,
  closeTab,
  layout,
  openFileTabs,
  openInPane,
  reloadTabFromDisk,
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
