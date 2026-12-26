// @vitest-environment jsdom
//
// What a move's answer says moved, as the file browser's tabs act on it. A 200 may name each top-level item that moved in `items`: where it went and the intent the server recorded, or none. A tab no pump holds follows an item that moved, whatever was recorded; a pumped tab moves only with an item that moved with no intent recorded, and otherwise looks its document up at the path it dialed, attach-only, until the server proves where it went. A list the page cannot check against its request says nothing, for every tab of the request: no tab moves, a pumped tab looks its document up, and a tab no pump holds is asked about at the move's end. An answer with no list is a server's that names none: a tab no pump holds takes its mapping and a pumped tab only looks. A no-op, a skip and a refusal the server answers before any rename moved nothing: no tab moves and nothing is asked of a tab that put nothing off while the move was out. A failed move that may have moved something lists the tree once, as a lost answer does, and a refusal or a failed copy lists nothing. A 200 that comes after the page's answer deadline is a lost answer: it is sent once, the tree is listed once, and no tab acts on what it names. Through the real tab, store, registry and sync modules, with every request answered by hand.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads: the pumped tabs below need one.
await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const inner = new FakeLockManager().client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
});

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

import "./docSyncReplica.svelte";
import { diskState, echo, errorFrame, hello, resume } from "../__tests__/replicaPump";
import { installRecovery } from "../__tests__/recoveryStorage";
import { blank, docSockets, DocSocket, goLive, installDocSockets, L1, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError, UncertainOutcomeError } from "../api/errors";
import { setFetchImpl, setSocketFactory } from "../api/transport";
import type { FileResponse, MoveResponse, TransferResponse } from "../api/types";
import { readCaret } from "./caretIndex";
import type { PushFrame } from "./replica/wire";
import { setNotifyHandler } from "./notify.svelte";
import { fbClipboardPaste, fbClipboardSet, fileOps, tree, ui } from "./store.svelte";
import { hubFor, pumpBindingOf, pumpFor, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import { ATTACH_RETRY_MIN_MS } from "./replica/pump";
import {
  clearRecentlyClosedTabsForTest,
  forgetFileChecksForTests,
  isAtOrUnder,
  layout,
  leavesByOwnMove,
  registerLiveSessionKind,
  renamesFollowed,
  scheduleMissingFileCheck,
  setTabCaret,
  setTabContentByPerson,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const A = "notes/a.md";
const B = "notes/b.md";
/// Two intents the server recorded.
const X = "4d".repeat(16);
const Y = "7e".repeat(16);

/// A live session kind that holds the server's word that a session's file went while a move this page asked for takes its path away, as a board's session does: told that a move ended, it asks again about each word under the move's source (`released`).
const heldRemoved = new Set<string>();
const released: string[] = [];
registerLiveSessionKind({
  save: async () => "classic",
  release: () => {},
  ownMoveEnded: (source) => {
    for (const path of [...heldRemoved]) {
      if (!isAtOrUnder(path, source) || leavesByOwnMove(path)) continue;
      heldRemoved.delete(path);
      released.push(path);
    }
  },
  savePaused: () => false,
  unflushed: () => false,
  fallbackSaved: () => {},
  tookDisk: () => {},
  tookResolution: () => false,
});

/// A request the page sent, answered by hand.
type Held<R> = { answer(response: R): void; fail(reason: unknown): void };

let moves: Held<MoveResponse>[];
let transfers: Held<TransferResponse>[];
/// Every read of the files route a check asks, by path.
let checked: string[];
/// Every GET a pump's check asks, by path, answered by hand.
let gets: { path: string; answer(found: "present" | "absent" | "unknown"): void }[];
let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  workspace.info = { root: "/w", label: "w" } as never;
  moves = [];
  transfers = [];
  checked = [];
  gets = [];
  heldRemoved.clear();
  released.length = 0;
  setNotifyHandler(() => {});
  installDocSockets();
  stop = installRecovery();
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "list").mockResolvedValue([]);
  vi.spyOn(api, "move").mockImplementation(() => new Promise((resolve, reject) => moves.push({ answer: resolve, fail: reject })));
  vi.spyOn(api, "fsTransfer").mockImplementation(() => new Promise((resolve, reject) => transfers.push({ answer: resolve, fail: reject })));
  // No file is at any path the files route reads: each was moved away.
  vi.spyOn(api, "read").mockImplementation(async (path) => {
    checked.push(path);
    throw new ApiError(404, `not found: ${path}`);
  });
  vi.spyOn(api, "probeFile").mockImplementation((path) => new Promise((resolve) => gets.push({ path, answer: resolve })));
  resetLayout([]);
});

afterEach(async () => {
  forgetFileChecksForTests();
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
  setFetchImpl(null);
  setNotifyHandler(() => {});
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
  ui.status = null;
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns(40);
  await settleLocks(10);
  flushSync();
  await turns(40);
}

/// `{root, path}` in the workspace.
const at = (path: unknown) => ({ root: "workspace", path });

/// One entry of `items`: the item at `from` moved to `to` under `intent`, or with none recorded.
function item(from: string, to: string, intent: string | null): Record<string, unknown> {
  return { from: at(from), to: at(to), intent_id: intent };
}

/// A 200 of `/api/move` naming `items`, or with no `items` field at all where none is given, as a server that names none answers.
function moveAnswer(from: string, to: string, items?: unknown): MoveResponse {
  const body = { renamed: [[from, to]], rewritten: [], conflicts: [] } as MoveResponse;
  return (items === undefined ? body : { ...body, items }) as MoveResponse;
}

/// A 200 of `/api/fs/transfer`, with no `items` field where none is given.
function transferAnswer(moved: { from: string; to: string }[], skipped: string[], items?: unknown): TransferResponse {
  const body: TransferResponse = { moved, skipped, conflicts: [] };
  return (items === undefined ? body : { ...body, items }) as TransferResponse;
}

/// The file browser moves `from` to `to`: the request is out once this returns. `answer` and `fail` end it and wait for the page to take that up.
async function sendMove(from: string, to: string): Promise<{ answer(r: MoveResponse): Promise<void>; fail(e: unknown): Promise<void> }> {
  const done = fileOps.moveTo(from, to);
  await settle();
  const request = moves.at(-1);
  if (request === undefined) expect.fail("no move sent");
  const ended = async (): Promise<void> => {
    await done;
    await settle();
  };
  return {
    answer: async (r) => {
      request.answer(r);
      await ended();
    },
    fail: async (e) => {
      request.fail(e);
      await ended();
    },
  };
}

/// The file browser moves `sources` into `destDir` by transfer: the request is out once this returns.
async function sendTransfer(sources: string[], destDir: string): Promise<{ answer(r: TransferResponse): Promise<void>; fail(e: unknown): Promise<void> }> {
  const done = fileOps.moveManyTo(sources, destDir);
  await settle();
  const request = transfers.at(-1);
  if (request === undefined) expect.fail("no transfer sent");
  const ended = async (): Promise<void> => {
    await done;
    await settle();
  };
  return {
    answer: async (r) => {
      request.answer(r);
      await ended();
    },
    fail: async (e) => {
      request.fail(e);
      await ended();
    },
  };
}

/// Puts `tab` into the pane.
function place(tab: FileTab): void {
  const pane = Object.values(layout.nodes).find((n): n is LeafNode => n.kind === "leaf");
  if (pane === undefined) resetLayout([tab]);
  else pane.tabs.push(tab);
}

/// A tab that holds `text` at `path`, as one opened and read earlier, with no pump.
function classic(id: string, path: string, text = "hello\n"): void {
  place(fileTab({ id, path, content: text, saved: text, savedMtimeNs: "1000000000", mode: "source" }));
}

/// A tab at `path` whose load bound a pump, its socket live at version 1 of L1 with `text`: the socket.
async function pumped(id: string, path: string, text = "hello\n", extra: Partial<FileResponse> = {}): Promise<DocSocket> {
  place(blank(id, path));
  await load(id, text, extra);
  await settle();
  expect(pumpBindingOf(readTab(id)!), "fixture: the load bound a pump").not.toBeNull();
  const live = docSockets.at(-1);
  if (live === undefined) expect.fail("no document socket opened");
  return live;
}

/// A tab's pump made live at version 1 of L1.
async function live(id: string, path: string, text = "hello\n"): Promise<DocSocket> {
  const s = await pumped(id, path, text);
  goLive(s);
  await settle();
  return s;
}

/// The document sockets opened since `from`: the path each dialed, whether it named the replica (an attach the server can look up), and what the page sent on it.
function dialsSince(from: number): { path: string | null; named: boolean; sent: unknown[] }[] {
  return docSockets.slice(from).map((s) => ({ path: s.param("path"), named: s.param("client") !== null, sent: s.sent }));
}

/// An attach-only dial of `path`, naming the replica.
const lookup = (path: string) => ({ path, named: true, sent: [] });

/// A document's move as an attachment hears it, under intent X at L1.
function moved(from: string, to: string, done: boolean): Record<string, unknown> {
  return { type: "moved", from, to, epoch: L1, intent_id: X, done };
}

/// How many listings of the whole tree were asked after the first `from` calls of `api.list`.
function rootListingsSince(from: number): number {
  return vi.mocked(api.list).mock.calls.slice(from).filter(([dir]) => dir === "").length;
}

/// A folder at `path`, as a listing names it.
const folder = (path: string) => ({ path, is_dir: true, mtime: null, size: 0 });

/// What a pumped tab shows of its pump: where it is, what stopped it, whether its file reads missing or is being checked, the follow it is in, and its text.
function pumpOf(id: string) {
  const r = replicaReading(id);
  return {
    path: readTab(id)?.path,
    stop: r?.stop ?? null,
    unverified: r?.unverified === true,
    missing: r?.missing === true,
    checking: r?.checking === true,
    following: pumpFor(id)?.following() ?? null,
    text: hubFor(id)?.text(),
  };
}

describe("/api/move: a 200 that names the item", () => {
  test("an item with its intent recorded: a tab no pump holds follows it; a pumped tab stays at its path and looks its document up there, attach-only, until the lookup and the probe prove it at the destination, where it moves once", async () => {
    classic("c", "notes/c.md");
    await live("p", A);
    const renames = renamesFollowed("p");
    const n = docSockets.length;
    const move = await sendMove("notes", "archive");
    await move.answer(moveAnswer("notes", "archive", [item("notes", "archive", X)]));
    const atAnswer = { c: readTab("c")?.path, p: pumpOf("p"), dials: dialsSince(n) };
    docSockets.at(-1)!.deliver(hello(), moved(A, "archive/a.md", true));
    await settle();
    docSockets.at(-1)!.deliver(hello(), resume(1, L1));
    await settle();

    expect({ atAnswer, p: pumpOf("p"), renames: renamesFollowed("p") - renames, dials: dialsSince(n) }).toEqual({
      atAnswer: {
        c: "archive/c.md",
        p: { path: A, stop: null, unverified: false, missing: false, checking: false, following: { phase: "old-path", target: A, evidence: "provisional" }, text: "hello\n" },
        dials: [lookup(A)],
      },
      p: { path: "archive/a.md", stop: null, unverified: false, missing: false, checking: false, following: null, text: "hello\n" },
      renames: 1,
      dials: [lookup(A), lookup("archive/a.md")],
    });
  });

  /// A pumped tab at A, live, and a tab no pump holds beside it under `notes`, whose move to `archive` the server answers with the folder's item moved with no intent recorded; `removed`, the word that the file went, comes on the pumped tab's socket while the move is out where asked. What the tabs show after.
  async function legacyItem(removed: boolean) {
    classic("c", "notes/c.md");
    const s = await live("p", A);
    const move = await sendMove("notes", "archive");
    if (removed) {
      s.deliver({ type: "removed" });
      await settle();
    }
    const during = pumpOf("p").checking;
    await move.answer(moveAnswer("notes", "archive", [item("notes", "archive", null)]));
    await vi.advanceTimersByTimeAsync(10_000);
    await settle();
    return { during, c: readTab("c")?.path, p: pumpOf("p"), missing: readTab("p")?.fileMissing ?? null, gets: gets.map((g) => g.path), checked };
  }
  const LEGACY_PATH = {
    c: "archive/c.md",
    p: { path: "archive/a.md", stop: "moved", unverified: false, missing: false, checking: false, following: null, text: "hello\n" },
    missing: null,
    gets: [],
    checked: [],
  };

  // The initiating window takes the rename's old path for an item the server moved with no intent recorded, whatever its pump heard while the move was out.
  test("an item with no intent recorded: a pumped tab whose file the server said was removed while the move was out moves to the destination with a tab no pump holds, its pump stops as a moved file's does with its text kept, and its check of the path it left ends with nothing read missing or asked", async () => {
    expect(await legacyItem(true)).toEqual({ during: true, ...LEGACY_PATH });
  });

  // A guard: a pump that heard nothing takes the same path.
  test("an item with no intent recorded: a pumped tab that heard nothing takes the same path (control)", async () => {
    expect(await legacyItem(false)).toEqual({ during: false, ...LEGACY_PATH });
  });

  test("a 200 with no items, a server's that names none: a tab no pump holds takes its mapping; a pumped tab stays and looks its document up, and once the lookup is refused and the file proved gone it reads missing with its text", async () => {
    classic("c", "notes/c.md");
    await live("p", A);
    const n = docSockets.length;
    const move = await sendMove("notes", "archive");
    await move.answer(moveAnswer("notes", "archive"));
    const atAnswer = { c: readTab("c")?.path, p: pumpOf("p"), dials: dialsSince(n) };
    docSockets.at(-1)!.deliver(hello(), errorFrame("attach-failed"));
    await settle();
    const asked = gets.map((g) => g.path);
    gets.at(-1)?.answer("absent");
    await settle();
    docSockets.at(-1)!.deliver(hello(), errorFrame("attach-failed"));
    await settle();

    expect({ atAnswer, asked, p: pumpOf("p"), dials: dialsSince(n) }).toEqual({
      atAnswer: {
        c: "archive/c.md",
        p: { path: A, stop: null, unverified: false, missing: false, checking: false, following: { phase: "old-path", target: A, evidence: "none" }, text: "hello\n" },
        dials: [lookup(A)],
      },
      asked: [A],
      p: { path: A, stop: null, unverified: false, missing: true, checking: false, following: null, text: "hello\n" },
      dials: [lookup(A), lookup(A)],
    });
  });

  test("a list the page cannot read: no tab moves and no caret, a pumped tab looks its document up, a tab no pump holds is asked about at the move's end, and the line says the move may have been made", async () => {
    classic("c", "notes/c.md");
    setTabCaret(readTab("c")!, 3, 3);
    await vi.advanceTimersByTimeAsync(400);
    await live("p", A);
    const n = docSockets.length;
    const listed = vi.mocked(api.list).mock.calls.length;
    const move = await sendMove("notes", "archive");
    await move.answer(moveAnswer("notes", "archive", [item("notes", "archive", "not an intent")]));
    await vi.advanceTimersByTimeAsync(400);

    expect({
      c: { path: readTab("c")?.path, missing: readTab("c")?.fileMissing != null, text: readTab("c")?.content },
      carets: { from: readCaret("notes/c.md"), to: readCaret("archive/c.md") },
      checked, p: pumpOf("p"), dials: dialsSince(n), status: ui.status,
      posts: moves.length, refreshes: vi.mocked(api.list).mock.calls.length - listed,
    }).toEqual({
      c: { path: "notes/c.md", missing: true, text: "hello\n" },
      carets: { from: { from: 3, to: 3 }, to: null },
      checked: ["notes/c.md"],
      p: { path: A, stop: null, unverified: false, missing: false, checking: false, following: { phase: "old-path", target: A, evidence: "none" }, text: "hello\n" },
      dials: [lookup(A)],
      status: "move may have completed: its answer did not say what moved",
      posts: 1,
      refreshes: 1,
    });
  });

  const ok = item(A, B, X);
  const without = (key: string) => Object.fromEntries(Object.entries(ok).filter(([k]) => k !== key));
  test.each([
    ["items that is not a list", { ...ok }],
    ["items that is null", null],
    ["an entry that is not an object", [A]],
    ["two entries", [ok, item("notes/c.md", "notes/d.md", Y)]],
    ["an entry with no from", [without("from")]],
    ["an entry with no to", [without("to")]],
    ["an entry with no intent_id", [without("intent_id")]],
    ["a from that is a bare path", [{ ...ok, from: A }]],
    ["a from with no root", [{ ...ok, from: { path: A } }]],
    ["a to under another root", [{ ...ok, to: { root: "filesystem", path: B } }]],
    ["an empty path", [{ ...ok, to: at("") }]],
    ["a path with a leading slash", [{ ...ok, from: at(`/${A}`) }]],
    ["a path with a trailing slash", [{ ...ok, to: at(`${B}/`) }]],
    ["a path with an empty part", [{ ...ok, to: at("notes//b.md") }]],
    ["a path with a . part", [{ ...ok, from: at("notes/./a.md") }]],
    ["a path with a .. part", [{ ...ok, to: at("notes/../b.md") }]],
    ["a path that is not a string", [{ ...ok, to: at(7) }]],
    ["an intent_id that is a number", [{ ...ok, intent_id: 7 }]],
    ["an intent_id in upper case", [{ ...ok, intent_id: X.toUpperCase() }]],
    ["an intent_id a digit short", [{ ...ok, intent_id: X.slice(1) }]],
    ["an intent_id that is not hex", [{ ...ok, intent_id: "g".repeat(32) }]],
    ["an item that moved the source to another path", [item(A, "notes/c.md", X)]],
    ["an item with no intent that moved the source to another path", [item(A, "notes/c.md", null)]],
    ["an item that moved another source to the destination", [item("notes/z.md", B, X)]],
  ] as const)("%s says nothing: the tab stays at its path and is asked about at the move's end", async (_what, items) => {
    classic("c", A);
    const move = await sendMove(A, B);
    await move.answer(moveAnswer(A, B, items));

    expect({ path: readTab("c")?.path, checked }).toEqual({ path: A, checked: [A] });
  });

  test("a pumped tab whose replica names no epoch yet stops on an item with its intent recorded, its text kept, and stays at its path", async () => {
    await pumped("p", A, "hello\n", { authority_version: undefined, authority_epoch: undefined });
    const n = docSockets.length;
    const move = await sendMove(A, B);
    await move.answer(moveAnswer(A, B, [item(A, B, X)]));

    expect({ p: pumpOf("p"), dials: dialsSince(n), gets: gets.length }).toEqual({
      p: { path: A, stop: "moved", unverified: false, missing: false, checking: false, following: null, text: "hello\n" },
      dials: [],
      gets: 0,
    });
  });

  // A guard: a tab whose text cannot be pumped is a classic tab in a page that pumps, and follows the item as any classic tab does.
  test("a tab whose file has Windows line endings follows an item with its intent recorded (control)", async () => {
    place(blank("crlf", A));
    await load("crlf", "one\r\ntwo\r\n");
    await settle();
    const pumpless = pumpBindingOf(readTab("crlf")!) === null;
    const move = await sendMove(A, B);
    await move.answer(moveAnswer(A, B, [item(A, B, X)]));

    expect({ pumpless, path: readTab("crlf")?.path, checked }).toEqual({ pumpless: true, path: B, checked: [] });
  });
});

describe("/api/move: nothing moved", () => {
  const NOTHING = [
    ["a no-op the 200 names with an empty list", (m: Awaited<ReturnType<typeof sendMove>>) => m.answer(moveAnswer("notes", "archive", []))],
    ["a 409 read whole", (m: Awaited<ReturnType<typeof sendMove>>) => m.fail(new ApiError(409, "destination exists: archive", { error: "destination exists: archive", code: "destination_exists" }))],
    ["a 409 read by its status alone", (m: Awaited<ReturnType<typeof sendMove>>) => m.fail(new ApiError(409, ""))],
    ["a 503 read whole", (m: Awaited<ReturnType<typeof sendMove>>) => m.fail(new ApiError(503, "path busy", { error: "path busy", code: "path_busy" }))],
    ["a 503 read by its status alone", (m: Awaited<ReturnType<typeof sendMove>>) => m.fail(new ApiError(503, ""))],
  ] as const;

  test.each(NOTHING)("%s: no tab moves, nothing is looked up or asked of a tab that put nothing off, and a word a session held for the move is asked again", async (_what, end) => {
    classic("c", "notes/c.md");
    await live("p", A);
    heldRemoved.add("notes/plan.excalidraw");
    const n = docSockets.length;
    const move = await sendMove("notes", "archive");
    await end(move);
    await vi.advanceTimersByTimeAsync(10_000);
    await settle();

    expect({ c: readTab("c")?.path, p: pumpOf("p"), dials: dialsSince(n), checked, gets: gets.map((g) => g.path), released }).toEqual({
      c: "notes/c.md",
      p: { path: A, stop: null, unverified: false, missing: false, checking: false, following: null, text: "hello\n" },
      dials: [],
      checked: [],
      gets: [],
      released: ["notes/plan.excalidraw"],
    });
  });

  // A guard: a word a pumped tab heard while the move was out is put off until its end, which takes it up.
  test("a refusal: a pumped tab that heard its file was removed while the move was out checks it at the move's end (control)", async () => {
    const s = await live("p", A);
    const move = await sendMove(A, B);
    s.deliver({ type: "removed" });
    await settle();
    const during = gets.length;
    await move.fail(new ApiError(409, "destination exists: notes/b.md"));

    expect({ during, gets: gets.map((g) => g.path), path: readTab("p")?.path }).toEqual({ during: 0, gets: [A], path: A });
  });

  // A guard: a word a classic tab's check heard while the move was out is asked again once, by the move's own entry, whatever the answer.
  test.each([
    ["refused", new ApiError(409, "destination exists: notes/b.md")],
    ["lost", new UncertainOutcomeError("POST", "/api/move", 10_000)],
  ] as const)("a move %s: a tab the move captured whose check was put off is asked again once (control)", async (_what, failure) => {
    classic("c", A);
    expect(setTabContentByPerson(readTab("c")!, "typed\n")).toBe("applied");
    const move = await sendMove(A, B);
    scheduleMissingFileCheck("c", A);
    await vi.advanceTimersByTimeAsync(500);
    await settle();
    const during = [...checked];
    await move.fail(failure);

    expect({ during, checked, missing: readTab("c")?.fileMissing != null }).toEqual({ during: [A], checked: [A, A], missing: true });
  });
});

describe("/api/move: an outcome the page cannot know", () => {
  test.each([
    ["a 500 the server answers while a move is being recovered", new ApiError(500, "move recovery pending", { error: "move recovery pending", code: "move_recovery_pending" })],
    ["another status", new ApiError(502, "bad gateway")],
    ["no answer in time", new UncertainOutcomeError("POST", "/api/move", 10_000)],
    ["a lost answer", new TypeError("Failed to fetch")],
  ] as const)("%s: no tab moves, a pumped tab looks its document up at once with nothing asked of the files route first, and a tab no pump holds is asked about", async (_what, failure) => {
    classic("c", "notes/c.md");
    await live("p", A);
    const n = docSockets.length;
    const move = await sendMove("notes", "archive");
    await move.fail(failure);

    expect({ c: readTab("c")?.path, checked, p: pumpOf("p"), dials: dialsSince(n), gets: gets.length }).toEqual({
      c: "notes/c.md",
      checked: ["notes/c.md"],
      p: { path: A, stop: null, unverified: false, missing: false, checking: false, following: { phase: "old-path", target: A, evidence: "none" }, text: "hello\n" },
      dials: [lookup(A)],
      gets: 0,
    });
  });

  const RECOVERING = new ApiError(500, "move recovery pending", { error: "move recovery pending", code: "move_recovery_pending" });
  test.each([
    ["a 500 the server answers while a move is being recovered", RECOVERING, "move failed: move recovery pending"],
    ["another status", new ApiError(502, "bad gateway"), "move failed: bad gateway"],
    ["a lost answer", new TypeError("Failed to fetch"), "move failed: Failed to fetch"],
    ["no answer in time (control)", new UncertainOutcomeError("POST", "/api/move", 10_000), "move may have completed: no answer within 10 s"],
  ] as const)("%s: the tree is listed once, with nothing listed while the move was out, and shows what the server holds", async (_what, failure, status) => {
    tree.entries = [];
    const listed = vi.mocked(api.list).mock.calls.length;
    const move = await sendMove("notes", "archive");
    const during = rootListingsSince(listed);
    vi.mocked(api.list).mockResolvedValue([folder("archive")]);
    await move.fail(failure);

    expect({ during, refreshes: rootListingsSince(listed), tree: tree.entries.map((e) => e.path), line: ui.status }).toEqual({
      during: 0, refreshes: 1, tree: ["archive"], line: status,
    });
  });

  test.each([
    ["another status", new ApiError(502, "bad gateway"), "move failed: bad gateway"],
    ["no answer in time", new UncertainOutcomeError("POST", "/api/move", 10_000), "move may have completed: no answer within 10 s"],
  ] as const)("%s: the one listing of the tree goes out once the move has ended, with no path still leaving by it", async (_what, failure, status) => {
    tree.entries = [];
    const listed = vi.mocked(api.list).mock.calls.length;
    const move = await sendMove("notes", "archive");
    const out = leavesByOwnMove(A);
    const leaving: boolean[] = [];
    vi.mocked(api.list).mockImplementation(async (dir) => {
      if (dir === "") leaving.push(leavesByOwnMove(A));
      return [folder("archive")];
    });
    await move.fail(failure);

    expect({ out, leaving, refreshes: rootListingsSince(listed), tree: tree.entries.map((e) => e.path), line: ui.status }).toEqual({
      out: true, leaving: [false], refreshes: 1, tree: ["archive"], line: status,
    });
  });

  test("a lost answer whose listing then fails: the move ends with its own words, and the tree says its listing failed", async () => {
    tree.entries = [];
    const listed = vi.mocked(api.list).mock.calls.length;
    const move = await sendMove("notes", "archive");
    vi.mocked(api.list).mockRejectedValue(new Error("busy"));
    await move.fail(new TypeError("Failed to fetch"));

    expect({ refreshes: rootListingsSince(listed), error: tree.error, line: ui.status }).toEqual({
      refreshes: 1, error: "busy", line: "move failed: Failed to fetch",
    });
  });

  // The move goes over the page's own request, with its 10 s answer deadline: the server's 200 names the item with its intent recorded, and comes too late to be read.
  test.each([
    ["its status in time and its body after the deadline", 9_900],
    ["status and body after the deadline", 10_300],
  ] as const)("a 200 with %s: one POST, the tree listed once, no tab moved by the late body, a pumped tab looking its document up until the server proves where it went, and nothing sent again", async (_what, statusAt) => {
    classic("c", "notes/c.md");
    await live("p", A);
    const renames = renamesFollowed("p");
    const n = docSockets.length;
    vi.mocked(api.move).mockRestore();
    const late = JSON.stringify(moveAnswer("notes", "archive", [item("notes", "archive", X)]));
    const posts: string[] = [];
    setFetchImpl((input, init) => {
      posts.push(`${init?.method ?? "GET"} ${new URL(String(input), "http://page").pathname}`);
      // As fetch does, the abort ends the request: a status not yet given rejects, and a body not yet read errors.
      return new Promise((resolve, reject) => {
        const aborted = () => new DOMException("The operation was aborted.", "AbortError");
        init?.signal?.addEventListener("abort", () => reject(aborted()));
        setTimeout(() => {
          const body = new ReadableStream<Uint8Array>({
            start(controller) {
              const bytes = setTimeout(() => {
                controller.enqueue(new TextEncoder().encode(late));
                controller.close();
              }, Math.max(10_300 - statusAt, 0));
              init?.signal?.addEventListener("abort", () => {
                clearTimeout(bytes);
                controller.error(aborted());
              });
            },
          });
          resolve(new Response(body, { status: 200, statusText: "OK", headers: { "content-type": "application/json" } }));
        }, statusAt);
      });
    });
    tree.entries = [];
    const listed = vi.mocked(api.list).mock.calls.length;
    const done = fileOps.moveTo("notes", "archive");
    await settle();
    const during = { posts: [...posts], listings: rootListingsSince(listed), dials: dialsSince(n) };
    await vi.advanceTimersByTimeAsync(10_300);
    await done;
    await settle();
    const ended = {
      c: readTab("c")?.path, checked: [...checked], p: pumpOf("p"), renames: renamesFollowed("p") - renames, dials: dialsSince(n), line: ui.status,
    };
    docSockets.at(-1)!.deliver(hello(), moved(A, "archive/a.md", true));
    await settle();
    docSockets.at(-1)!.deliver(hello(), resume(1, L1));
    await settle();
    const proved = { p: pumpOf("p"), renames: renamesFollowed("p") - renames, dials: dialsSince(n) };
    await vi.advanceTimersByTimeAsync(60_000);
    await settle();

    expect({ during, ended, proved, posts, listings: rootListingsSince(listed), c: readTab("c")?.path, renames: renamesFollowed("p") - renames }).toEqual({
      during: { posts: ["POST /api/move"], listings: 0, dials: [] },
      ended: {
        c: "notes/c.md",
        checked: ["notes/c.md"],
        p: { path: A, stop: null, unverified: false, missing: false, checking: false, following: { phase: "old-path", target: A, evidence: "none" }, text: "hello\n" },
        renames: 0,
        dials: [lookup(A)],
        line: "move may have completed: no answer within 10 s",
      },
      proved: {
        p: { path: "archive/a.md", stop: null, unverified: false, missing: false, checking: false, following: null, text: "hello\n" },
        renames: 1,
        dials: [lookup(A), lookup("archive/a.md")],
      },
      posts: ["POST /api/move"],
      listings: 1,
      c: "notes/c.md",
      renames: 1,
    });
  });

  test.each([
    ["a 409", new ApiError(409, "destination exists: archive")],
    ["a 503", new ApiError(503, "path busy")],
  ] as const)("a refusal the server answers before any rename, %s: the tree is not listed again (control)", async (_what, failure) => {
    tree.entries = [];
    const listed = vi.mocked(api.list).mock.calls.length;
    const move = await sendMove("notes", "archive");
    await move.fail(failure);

    expect(rootListingsSince(listed)).toBe(0);
  });
});

describe("/api/fs/transfer", () => {
  test("a valid answer: an item that landed under a suffix takes its tab there, a pumped tab looks its document up, an empty folder's item stands beside them, and a skipped source's tab stays with nothing asked", async () => {
    classic("a", "notes/a.md");
    await live("p", "notes/p.md");
    classic("s", "notes/s.md");
    const n = docSockets.length;
    const move = await sendTransfer(["notes/a.md", "notes/p.md", "notes/e", "notes/s.md"], "out");
    await move.answer(transferAnswer(
      [{ from: "notes/a.md", to: "out/a copy.md" }, { from: "notes/p.md", to: "out/p.md" }, { from: "notes/e", to: "out/e" }],
      ["notes/s.md"],
      [item("notes/a.md", "out/a copy.md", X), item("notes/p.md", "out/p.md", Y), item("notes/e", "out/e", null)],
    ));

    expect({ a: readTab("a")?.path, s: readTab("s")?.path, p: pumpOf("p"), dials: dialsSince(n), checked, status: ui.status }).toEqual({
      a: "out/a copy.md",
      s: "notes/s.md",
      p: { path: "notes/p.md", stop: null, unverified: false, missing: false, checking: false, following: { phase: "old-path", target: "notes/p.md", evidence: "provisional" }, text: "hello\n" },
      dials: [lookup("notes/p.md")],
      checked: [],
      status: "1 name already taken: out/a.md landed as out/a copy.md; 1 not moved: notes/s.md",
    });
  });

  test("an answer with no items, a server's that names none: a tab no pump holds takes its pair, and a pumped tab stays and looks its document up", async () => {
    classic("a", "notes/a.md");
    await live("p", "notes/p.md");
    const n = docSockets.length;
    const move = await sendTransfer(["notes/a.md", "notes/p.md"], "out");
    await move.answer(transferAnswer([{ from: "notes/a.md", to: "out/a.md" }, { from: "notes/p.md", to: "out/p.md" }], []));

    expect({ a: readTab("a")?.path, p: pumpOf("p"), dials: dialsSince(n) }).toEqual({
      a: "out/a.md",
      p: { path: "notes/p.md", stop: null, unverified: false, missing: false, checking: false, following: { phase: "old-path", target: "notes/p.md", evidence: "none" }, text: "hello\n" },
      dials: [lookup("notes/p.md")],
    });
  });

  test("a requested source a valid answer neither moved nor skipped says nothing of itself alone: its pumped tab looks its document up while the moved item's tab follows", async () => {
    classic("a", "notes/a.md");
    await live("p", "notes/p.md");
    const n = docSockets.length;
    const move = await sendTransfer(["notes/a.md", "notes/p.md"], "out");
    await move.answer(transferAnswer([{ from: "notes/a.md", to: "out/a.md" }], [], [item("notes/a.md", "out/a.md", X)]));

    expect({ a: readTab("a")?.path, p: pumpOf("p"), dials: dialsSince(n), gets: gets.length }).toEqual({
      a: "out/a.md",
      p: { path: "notes/p.md", stop: null, unverified: false, missing: false, checking: false, following: { phase: "old-path", target: "notes/p.md", evidence: "none" }, text: "hello\n" },
      dials: [lookup("notes/p.md")],
      gets: 0,
    });
  });

  test("a transfer that failed after it may have moved earlier items: no tab moves, a pumped tab looks its document up with nothing asked first, and a tab no pump holds is asked about", async () => {
    classic("a", "notes/a.md");
    await live("p", "notes/p.md");
    const n = docSockets.length;
    const move = await sendTransfer(["notes/a.md", "notes/p.md"], "out");
    await move.fail(new ApiError(500, "no space left on device"));

    expect({ a: readTab("a")?.path, checked, p: pumpOf("p"), dials: dialsSince(n), gets: gets.length }).toEqual({
      a: "notes/a.md",
      checked: ["notes/a.md"],
      p: { path: "notes/p.md", stop: null, unverified: false, missing: false, checking: false, following: { phase: "old-path", target: "notes/p.md", evidence: "none" }, text: "hello\n" },
      dials: [lookup("notes/p.md")],
      gets: 0,
    });
  });

  test.each([
    ["a 500", new ApiError(500, "no space left on device"), "move failed: no space left on device"],
    ["a lost answer", new TypeError("Failed to fetch"), "move failed: Failed to fetch"],
    ["no answer in time (control)", new UncertainOutcomeError("POST", "/api/fs/transfer", 10_000), "move may have completed: no answer within 10 s"],
  ] as const)("a move that failed with %s: the tree is listed once, with nothing listed while the move was out, and shows what the server holds", async (_what, failure, status) => {
    tree.entries = [];
    const listed = vi.mocked(api.list).mock.calls.length;
    const move = await sendTransfer(["notes/a.md", "notes/b.md"], "out");
    const during = rootListingsSince(listed);
    vi.mocked(api.list).mockResolvedValue([folder("out")]);
    await move.fail(failure);

    expect({ during, refreshes: rootListingsSince(listed), tree: tree.entries.map((e) => e.path), line: ui.status }).toEqual({
      during: 0, refreshes: 1, tree: ["out"], line: status,
    });
  });

  test.each([
    ["another status", new ApiError(502, "bad gateway"), "move failed: bad gateway"],
    ["no answer in time", new UncertainOutcomeError("POST", "/api/fs/transfer", 10_000), "move may have completed: no answer within 10 s"],
  ] as const)("a move that failed with %s: the one listing of the tree goes out once the move has ended, with no source still leaving by it", async (_what, failure, status) => {
    tree.entries = [];
    const listed = vi.mocked(api.list).mock.calls.length;
    const move = await sendTransfer(["notes/a.md", "notes/b.md"], "out");
    const out = leavesByOwnMove(A);
    const leaving: boolean[] = [];
    vi.mocked(api.list).mockImplementation(async (dir) => {
      if (dir === "") leaving.push(leavesByOwnMove(A));
      return [folder("out")];
    });
    await move.fail(failure);

    expect({ out, leaving, refreshes: rootListingsSince(listed), tree: tree.entries.map((e) => e.path), line: ui.status }).toEqual({
      out: true, leaving: [false], refreshes: 1, tree: ["out"], line: status,
    });
  });

  test("a move that failed with a lost answer, whose listing then fails: the move ends with its own words, and the tree says its listing failed", async () => {
    tree.entries = [];
    const listed = vi.mocked(api.list).mock.calls.length;
    const move = await sendTransfer(["notes/a.md"], "out");
    vi.mocked(api.list).mockRejectedValue(new Error("busy"));
    await move.fail(new TypeError("Failed to fetch"));

    expect({ refreshes: rootListingsSince(listed), error: tree.error, line: ui.status }).toEqual({
      refreshes: 1, error: "busy", line: "move failed: Failed to fetch",
    });
  });

  // A guard: a copy that failed moved nothing, so nothing is listed for it.
  test("a copy that failed with a 500: the tree is not listed again (control)", async () => {
    tree.entries = [];
    fbClipboardSet("copy", ["notes/a.md"]);
    const done = fbClipboardPaste("out");
    await settle();
    const listed = vi.mocked(api.list).mock.calls.length;
    transfers.at(-1)!.fail(new ApiError(500, "no space left on device"));
    await done;
    await settle();

    expect(rootListingsSince(listed)).toBe(0);
  });

  // A guard: a copy that got no answer in time may have landed, so the tree is listed once for it, as for a move.
  test("a copy that got no answer in time: the tree is listed once, and the line says the paste may have completed (control)", async () => {
    tree.entries = [];
    fbClipboardSet("copy", ["notes/a.md"]);
    const done = fbClipboardPaste("out");
    await settle();
    const listed = vi.mocked(api.list).mock.calls.length;
    vi.mocked(api.list).mockResolvedValue([folder("out")]);
    transfers.at(-1)!.fail(new UncertainOutcomeError("POST", "/api/fs/transfer", 10_000));
    await done;
    await settle();

    expect({ refreshes: rootListingsSince(listed), tree: tree.entries.map((e) => e.path), line: ui.status }).toEqual({
      refreshes: 1, tree: ["out"], line: "paste may have completed: no answer within 10 s",
    });
  });

  const MOVED = [{ from: "notes/a.md", to: "out/a.md" }, { from: "notes/b.md", to: "out/b.md" }];
  const ITEMS = [item("notes/a.md", "out/a.md", X), item("notes/b.md", "out/b.md", Y)];
  test.each([
    ["items that is not a list", MOVED, [], "items"],
    ["an item fewer than moved", MOVED, [], [ITEMS[0]]],
    ["an item more than moved", [MOVED[0]], [], ITEMS],
    ["an item unlike its moved pair", MOVED, [], [item("notes/a.md", "out/a2.md", X), ITEMS[1]]],
    ["items out of the order of moved", MOVED, [], [ITEMS[1], ITEMS[0]]],
    ["moved out of the request's order", [MOVED[1], MOVED[0]], [], [ITEMS[1], ITEMS[0]]],
    ["a moved source the request did not name", [{ from: "notes/x.md", to: "out/x.md" }, MOVED[1]], [], [item("notes/x.md", "out/x.md", X), ITEMS[1]]],
    ["a source moved twice", [MOVED[0], { from: "notes/a.md", to: "out/a copy.md" }], [], [ITEMS[0], item("notes/a.md", "out/a copy.md", Y)]],
    ["a destination below the folder", [{ from: "notes/a.md", to: "out/sub/a.md" }, MOVED[1]], [], [item("notes/a.md", "out/sub/a.md", X), ITEMS[1]]],
    ["a destination in another folder", [{ from: "notes/a.md", to: "else/a.md" }, MOVED[1]], [], [item("notes/a.md", "else/a.md", X), ITEMS[1]]],
    ["a skipped source that also moved", MOVED, ["notes/a.md"], ITEMS],
    ["a skipped source the request did not name", MOVED, ["notes/x.md"], ITEMS],
    ["two items to one destination", [{ from: "notes/a.md", to: "out/x.md" }, { from: "notes/b.md", to: "out/x.md" }], [], [item("notes/a.md", "out/x.md", X), item("notes/b.md", "out/x.md", Y)]],
    ["two items under one intent", MOVED, [], [ITEMS[0], item("notes/b.md", "out/b.md", X)]],
  ] as const)("%s says nothing for the whole answer: every tab stays at its path and is asked about at the move's end", async (_what, movedPairs, skipped, items) => {
    classic("a", "notes/a.md");
    classic("b", "notes/b.md");
    const move = await sendTransfer(["notes/a.md", "notes/b.md"], "out");
    await move.answer(transferAnswer([...movedPairs], [...skipped], items));

    expect({ a: readTab("a")?.path, b: readTab("b")?.path, checked: [...checked].sort(), status: ui.status }).toEqual({
      a: "notes/a.md", b: "notes/b.md", checked: ["notes/a.md", "notes/b.md"],
      status: "move may have completed: its answer did not say what moved",
    });
  });

  test("an item whose source is its destination says nothing for the whole answer: the moved tab stays at its path", async () => {
    classic("a", "notes/a.md");
    const move = await sendTransfer(["notes/a.md", "out/b.md"], "out");
    await move.answer(transferAnswer(
      [{ from: "notes/a.md", to: "out/a.md" }, { from: "out/b.md", to: "out/b.md" }],
      [],
      [item("notes/a.md", "out/a.md", X), item("out/b.md", "out/b.md", Y)],
    ));

    expect({ a: readTab("a")?.path, checked }).toEqual({ a: "notes/a.md", checked: ["notes/a.md"] });
  });

  // A guard: only a recorded intent is one item's own; items moved with none recorded share nothing.
  test("two items with no intent recorded are no duplicate: each tab follows its item (control)", async () => {
    classic("a", "notes/a.md");
    classic("b", "notes/b.md");
    const move = await sendTransfer(["notes/a.md", "notes/b.md"], "out");
    await move.answer(transferAnswer(MOVED, [], [item("notes/a.md", "out/a.md", null), item("notes/b.md", "out/b.md", null)]));

    expect({ a: readTab("a")?.path, b: readTab("b")?.path, checked }).toEqual({ a: "out/a.md", b: "out/b.md", checked: [] });
  });

  // A guard: a copy moves nothing, so its answer is read for no tab.
  test("a copy: a pumped tab at the source stays live where it is (control)", async () => {
    await live("p", "notes/p.md");
    const n = docSockets.length;
    fbClipboardSet("copy", ["notes/p.md"]);
    const done = fbClipboardPaste("out");
    await settle();
    transfers.at(-1)!.answer(transferAnswer([{ from: "notes/p.md", to: "out/p.md" }], [], []));
    await done;
    await settle();

    expect({ p: pumpOf("p"), dials: dialsSince(n), gets: gets.length }).toEqual({
      p: { path: "notes/p.md", stop: null, unverified: false, missing: false, checking: false, following: null, text: "hello\n" },
      dials: [],
      gets: 0,
    });
  });
});

describe("the answer and the server's word of the move, in either order", () => {
  test("the 200 first: the pumped tab's lookup starts at the answer, a late word on the socket it left adds nothing, and the probe moves it once", async () => {
    const s = await live("p", A);
    const renames = renamesFollowed("p");
    const n = docSockets.length;
    const move = await sendMove(A, B);
    await move.answer(moveAnswer(A, B, [item(A, B, X)]));
    s.deliver(moved(A, B, false));
    await settle();
    const afterFrame = dialsSince(n);
    docSockets.at(-1)!.deliver(hello(), moved(A, B, true));
    await settle();
    docSockets.at(-1)!.deliver(hello(), resume(1, L1));
    await settle();

    expect({ afterFrame, dials: dialsSince(n), p: pumpOf("p"), renames: renamesFollowed("p") - renames }).toEqual({
      afterFrame: [lookup(A)],
      dials: [lookup(A), lookup(B)],
      p: { path: B, stop: null, unverified: false, missing: false, checking: false, following: null, text: "hello\n" },
      renames: 1,
    });
  });

  test("the word first: the 200 that arrives while its lookup is out adds evidence to that follow and dials nothing, and the probe moves the tab once", async () => {
    const s = await live("p", A);
    const renames = renamesFollowed("p");
    const n = docSockets.length;
    const move = await sendMove(A, B);
    s.deliver(moved(A, B, false));
    await settle();
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    await settle();
    const before = dialsSince(n);
    await move.answer(moveAnswer(A, B, [item(A, B, X)]));
    const afterAnswer = { dials: dialsSince(n), path: readTab("p")?.path };
    docSockets.at(-1)!.deliver(hello(), moved(A, B, true));
    await settle();
    docSockets.at(-1)!.deliver(hello(), resume(1, L1));
    await settle();

    expect({ before, afterAnswer, dials: dialsSince(n), p: pumpOf("p"), renames: renamesFollowed("p") - renames }).toEqual({
      before: [lookup(A)],
      afterAnswer: { dials: [lookup(A)], path: A },
      dials: [lookup(A), lookup(B)],
      p: { path: B, stop: null, unverified: false, missing: false, checking: false, following: null, text: "hello\n" },
      renames: 1,
    });
  });

  // A guard: the tab followed the move and moved back by the time the 200 arrives, so its entry no longer stands.
  test("a 200 late after the tab followed its file away and back changes nothing (control)", async () => {
    const s = await live("p", A);
    const renames = renamesFollowed("p");
    const move = await sendMove(A, B);
    s.deliver(moved(A, B, false));
    await settle();
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    docSockets.at(-1)!.deliver(hello(), moved(A, B, true));
    await settle();
    docSockets.at(-1)!.deliver(hello(), resume(1, L1));
    await settle();
    const atB = readTab("p")?.path;
    docSockets.at(-1)!.deliver({ ...moved(B, A, false), intent_id: Y });
    await settle();
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    docSockets.at(-1)!.deliver(hello(), { ...moved(B, A, true), intent_id: Y });
    await settle();
    docSockets.at(-1)!.deliver(hello(), resume(1, L1));
    await settle();
    const n = docSockets.length;
    await move.answer(moveAnswer(A, B, [item(A, B, X)]));

    expect({ atB, p: pumpOf("p"), renames: renamesFollowed("p") - renames, dials: dialsSince(n) }).toEqual({
      atB: B,
      p: { path: A, stop: null, unverified: false, missing: false, checking: false, following: null, text: "hello\n" },
      renames: 2,
      dials: [],
    });
  });
});

describe("the answer and the server's word of the move, in either order, over the sync route", () => {
  /// An exchange of the sync route, held until the test answers it.
  type Exchange = { body: Record<string, unknown>; answer(frames: unknown[]): void };

  /// Makes the sync route the only one, every document socket refused, and answers each exchange by hand: the exchanges, in order.
  function syncOnly(): Exchange[] {
    const calls: Exchange[] = [];
    setSocketFactory((url) => {
      if (new URL(url).pathname.endsWith("/api/doc/ws")) throw new Error("no sockets here");
      return new DocSocket(url) as unknown as WebSocket;
    });
    vi.spyOn(api, "docSync").mockImplementation((body) =>
      new Promise((resolve) => calls.push({ body: body as Record<string, unknown>, answer: (frames) => resolve({ status: 200, body: { frames } }) })));
    return calls;
  }

  /// Answers the newest exchange with a hello, then `frames`.
  async function answerLast(calls: Exchange[], ...frames: unknown[]): Promise<void> {
    (calls.at(-1) ?? expect.fail("no exchange was sent")).answer([hello(), ...frames]);
    await settle();
  }

  /// A tab at `A` whose load bound a pump that the sync route answered at version 1 of L1, then "hello!\n" typed: the exchange carrying its push, out and unanswered.
  async function carryingOverSync(calls: Exchange[]): Promise<{ carrying: Exchange; pushed: PushFrame }> {
    place(blank("p", A));
    await load("p", "hello\n");
    await settle();
    expect(pumpBindingOf(readTab("p")!), "fixture: the load bound a pump").not.toBeNull();
    await answerLast(calls, resume(1, L1), ...diskState());
    expect(setTabContentByPerson(readTab("p")!, "hello!\n")).toBe("applied");
    await settle();
    const carrying = calls.at(-1)!;
    return { carrying, pushed: carrying.body.push as PushFrame };
  }

  /// The exchanges posted from the `from`th on: the path each named, whether it named the replica, its query's base, and what it carried.
  function exchangesSince(calls: Exchange[], from: number) {
    return calls.slice(from).map((c) => ({
      path: c.body.path, named: typeof c.body.client === "string", epoch: c.body.epoch, version: c.body.version,
      seqs: (c.body.push as PushFrame | undefined)?.updates.map((u) => u.seq), flush: c.body.flush,
    }));
  }

  /// An attach-only exchange at `path`, naming the replica at version 1 of L1.
  const lookupOverSync = (path: string) => ({ path, named: true, epoch: L1, version: 1, seqs: undefined, flush: undefined });

  /// The exchanges from the `from`th on that went anywhere but `B` or carried a push or a flush: once the edit landed at `B`, the attaches the route goes on making there carry nothing.
  function carriedSince(calls: Exchange[], from: number) {
    return exchangesSince(calls, from).filter((e) => e.path !== B || e.seqs !== undefined || e.flush !== undefined);
  }

  test("the 200 first: the pumped tab's lookup starts at the answer, the move's word in the reply of the exchange it cut short adds nothing, and the probe moves it once with its edit landed once", async () => {
    const calls = syncOnly();
    const { carrying, pushed } = await carryingOverSync(calls);
    const renames = renamesFollowed("p");
    const n = calls.length;
    const move = await sendMove(A, B);
    await move.answer(moveAnswer(A, B, [item(A, B, X)]));
    const atAnswer = exchangesSince(calls, n);
    carrying.answer([hello(), resume(1, L1), ...diskState(), moved(A, B, false)]);
    await settle();
    const afterFrame = exchangesSince(calls, n);
    await answerLast(calls, moved(A, B, true));
    await answerLast(calls, echo(pushed), ...diskState());
    const proved = exchangesSince(calls, n);
    await vi.advanceTimersByTimeAsync(60_000);
    await settle();

    expect({ atAnswer, afterFrame, proved, p: pumpOf("p"), renames: renamesFollowed("p") - renames, carriedLater: carriedSince(calls, n + 2) }).toEqual({
      atAnswer: [lookupOverSync(A)],
      afterFrame: [lookupOverSync(A)],
      proved: [lookupOverSync(A), lookupOverSync(B)],
      p: { path: B, stop: null, unverified: false, missing: false, checking: false, following: null, text: "hello!\n" },
      renames: 1,
      carriedLater: [],
    });
  });

  test("the word first: the 200 that arrives while its lookup is out adds evidence to that follow and posts nothing, and the probe moves the tab once with its edit landed once", async () => {
    const calls = syncOnly();
    const { carrying, pushed } = await carryingOverSync(calls);
    const renames = renamesFollowed("p");
    const n = calls.length;
    const move = await sendMove(A, B);
    carrying.answer([hello(), resume(1, L1), ...diskState(), moved(A, B, false)]);
    await settle();
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    await settle();
    const before = { exchanges: exchangesSince(calls, n), following: pumpFor("p")?.following() ?? null };
    await move.answer(moveAnswer(A, B, [item(A, B, X)]));
    const afterAnswer = { exchanges: exchangesSince(calls, n), path: readTab("p")?.path, following: pumpFor("p")?.following() ?? null };
    await answerLast(calls, moved(A, B, true));
    await answerLast(calls, echo(pushed), ...diskState());
    const proved = exchangesSince(calls, n);
    await vi.advanceTimersByTimeAsync(60_000);
    await settle();

    expect({ before, afterAnswer, proved, p: pumpOf("p"), renames: renamesFollowed("p") - renames, carriedLater: carriedSince(calls, n + 2) }).toEqual({
      before: { exchanges: [lookupOverSync(A)], following: { phase: "old-path", target: A, evidence: "provisional" } },
      afterAnswer: { exchanges: [lookupOverSync(A)], path: A, following: { phase: "old-path", target: A, evidence: "provisional" } },
      proved: [lookupOverSync(A), lookupOverSync(B)],
      p: { path: B, stop: null, unverified: false, missing: false, checking: false, following: null, text: "hello!\n" },
      renames: 1,
      carriedLater: [],
    });
  });
});

describe("a pumped tab stopped because a move could not be verified", () => {
  test.each([
    ["an item with no intent recorded", [item(A, B, null)]],
    ["an item with its intent recorded", [item(A, B, X)]],
    ["no items", undefined],
  ] as const)("stays where it stopped, its text kept, whatever the late 200 says: %s", async (_what, items) => {
    const s = await live("p", A);
    const move = await sendMove(A, B);
    s.deliver(errorFrame("move-unverified"));
    await settle();
    const n = docSockets.length;
    await move.answer(moveAnswer(A, B, items));

    expect({ p: pumpOf("p"), dials: dialsSince(n), gets: gets.length }).toEqual({
      p: { path: A, stop: "moved", unverified: true, missing: false, checking: false, following: null, text: "hello\n" },
      dials: [],
      gets: 0,
    });
  });

  // A `moved` the pump cannot follow is a word that the document may have moved that nothing proves: the stop it takes is unverified too.
  test.each([
    ["a done:true on its live socket", moved(A, B, true)],
    ["a done:false for another epoch", { ...moved(A, B, false), epoch: "2".repeat(32) }],
    ["a done:false with no intent", { ...moved(A, B, false), intent_id: undefined }],
  ] as const)("stays where it stopped, its text kept, when the late 200 names the item with no intent recorded after %s", async (_what, frame) => {
    const s = await live("p", A);
    const move = await sendMove(A, B);
    s.deliver(frame);
    await settle();
    const stopped = pumpOf("p");
    const n = docSockets.length;
    await move.answer(moveAnswer(A, B, [item(A, B, null)]));

    expect({ stopped, p: pumpOf("p"), dials: dialsSince(n), gets: gets.length }).toEqual({
      stopped: { path: A, stop: "moved", unverified: true, missing: false, checking: false, following: null, text: "hello\n" },
      p: { path: A, stop: "moved", unverified: true, missing: false, checking: false, following: null, text: "hello\n" },
      dials: [],
      gets: 0,
    });
  });

  // Ahead of its socket's hello a `moved` is no word to follow either, and the stop it takes is unverified too.
  test.each([
    ["a moved with no fields", { type: "moved" }],
    ["a done:true for its path", moved(A, B, true)],
  ] as const)("stays where it stopped, its text kept, when the late 200 names the item with no intent recorded after %s ahead of its socket's hello", async (_what, frame) => {
    const s = await pumped("p", A);
    const move = await sendMove(A, B);
    s.deliver(frame);
    await settle();
    const stopped = pumpOf("p");
    const n = docSockets.length;
    await move.answer(moveAnswer(A, B, [item(A, B, null)]));

    expect({ stopped, p: pumpOf("p"), dials: dialsSince(n), gets: gets.length }).toEqual({
      stopped: { path: A, stop: "moved", unverified: true, missing: false, checking: false, following: null, text: "hello\n" },
      p: { path: A, stop: "moved", unverified: true, missing: false, checking: false, following: null, text: "hello\n" },
      dials: [],
      gets: 0,
    });
  });
});
