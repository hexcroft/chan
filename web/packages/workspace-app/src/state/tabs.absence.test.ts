// @vitest-environment jsdom
//
// Every word the page hears that a pumped tab's file may be gone reaches the pump's one absence check, through the real tab, registry and sync modules in a page with Web Locks: the watcher's removal, a reload whose read finds no file, and the end of this page's own move that leaves the tab where it was. None of them marks the tab missing itself or reads the file as a classic tab's check does; the check asks the files route for the address, then the document route, and only the refusal of the fresh attach a current 404 entitles marks the tab missing. While the page's own move takes the path away the check asks nothing. A pump that follows the file, or has stopped, takes no such word at a move's end. Save here waits on an unresolved check, whatever the page has marked, and opens on the check's own proof. A Reload whose read finds no file under a pump a move stopped marks nothing, and Save here creates nothing there. After the pump followed the file to a new path, a later check asks about the new path. A late answer of the page's own move whose intent the pump already followed, away and back, starts no lookup and asks nothing, while a newer move is still followed.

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
import { diskState, errorFrame, hello, L1, resume } from "../__tests__/replicaPump";
import { installRecovery, storedCopyText } from "../__tests__/recoveryStorage";
import { blank, DocSocket, docSockets, goLive, installDocSockets, lastDocSocket, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { ATTACH_RETRY_MIN_MS } from "./replica/pump";
import { pumpFor, replicaReadingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import { readMoveAnswer, type SourceEvidence } from "../api/moveEvidence";
import {
  answerOwnMove,
  clearRecentlyClosedTabsForTest,
  endOwnMove,
  forceReloadFromDisk,
  forgetFileChecksForTests,
  issueOwnMove,
  ownMoveIsOut,
  reloadTabFromDisk,
  saveMissingReplicaHere,
  scheduleMissingFileCheck,
  setTabContentByPerson,
  type OwnMove,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const OTHER = "other-tab";
const A = "notes/a.md";
const A2 = "notes/c.md";
const B = "notes/b.md";

/// The moves this page has out in a test, ended at its end.
let out: string[][];
/// The moves sent with their tabs captured (`sendMove`) and not yet ended, ended at the test's end.
let sent: OwnMove[];
/// Each GET the pumps' checks asked, by path, answered by hand.
let gets: { path: string; answer(found: "present" | "absent" | "unknown"): void }[];
let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  workspace.info = { root: "/w", label: "w" } as never;
  out = [];
  sent = [];
  gets = [];
  setNotifyHandler(() => {});
  installDocSockets();
  stop = installRecovery();
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "probeFile").mockImplementation((path) => new Promise((resolve) => gets.push({ path, answer: resolve })));
});

afterEach(async () => {
  for (const sources of out) ownMoveIsOut(sources, false);
  for (const move of sent) endOwnMove(move);
  forgetFileChecksForTests();
  stop();
  resetTabDocsForTests();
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
  await settleLocks(10);
  flushSync();
  await turns();
}

/// A tab at `path` live over "hello\\n".
async function pumped(id = TAB, path = A): Promise<void> {
  resetLayout([blank(id, path)]);
  await load(id, "hello\n");
  await settle();
  goLive();
  await settle();
}

/// The last GET a check asked, answered.
async function answerGet(found: "present" | "absent" | "unknown"): Promise<string> {
  const get = gets[gets.length - 1];
  if (get === undefined) expect.fail("no GET was asked");
  get.answer(found);
  await settle();
  return get.path;
}

/// What the tab's pump and the page say of its file.
function said(id = TAB) {
  const t = readTab(id)!;
  const r = replicaReadingOf(t);
  return { checking: r?.checking, unchecked: r?.unchecked, missing: r?.missing, stop: r?.stop ?? null, pageMissing: t.fileMissing };
}
const CHECKING = { checking: true, unchecked: true, missing: false, stop: null, pageMissing: null };
const MISSING = { checking: false, unchecked: false, missing: true, stop: null, pageMissing: null };

/// A move this page asked for of `sources` is on its way.
function moveOut(sources: string[]): void {
  out.push(sources);
  ownMoveIsOut(sources, true);
}

function moveEnded(sources: string[]): void {
  out = out.filter((s) => s !== sources);
  ownMoveIsOut(sources, false);
}

function moved(from: string, to: string, done: boolean): Record<string, unknown> {
  return { type: "moved", from, to, epoch: L1, intent_id: "7a".repeat(16), done };
}

/// The fresh attach a 404 entitled is refused.
async function refuseFresh(): Promise<string | null> {
  const s = lastDocSocket();
  s.deliver(hello(), errorFrame("attach-failed"));
  await settle();
  return s.param("path");
}

describe("each word that a pumped tab's file may be gone reaches its pump's check", () => {
  test("the watcher's removal: a GET of the tab's path, then the fresh attach its 404 entitles, whose refusal marks the tab missing, with no read of the file", async () => {
    await pumped();
    const read = vi.spyOn(api, "read");
    const live = lastDocSocket();

    scheduleMissingFileCheck(TAB, A);
    await settle();
    const asked = { gets: gets.map((g) => g.path), closed: live.closed, said: said() };
    await answerGet("absent");
    const afterGet = { sockets: docSockets.length, said: said() };
    const freshAt = await refuseFresh();

    expect({ asked, afterGet, freshAt, said: said(), reads: read.mock.calls.length }).toEqual({
      asked: { gets: [A], closed: true, said: CHECKING },
      afterGet: { sockets: 2, said: CHECKING },
      freshAt: A,
      said: MISSING,
      reads: 0,
    });
  });

  test("a reload whose read finds no file: nothing is marked by the read, and the pump's check proves the file gone first", async () => {
    await pumped();
    vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(404, "not found"));

    await reloadTabFromDisk(TAB);
    await settle();
    const reloaded = { gets: gets.map((g) => g.path), said: said(), error: readTab(TAB)!.error };
    await answerGet("absent");
    await refuseFresh();

    expect({ reloaded, said: said() }).toEqual({
      reloaded: { gets: [A], said: CHECKING, error: null },
      said: MISSING,
    });
  });

  test("the end of this page's own move that left the tab where it was: the pump's check, never a read of the file", async () => {
    await pumped();
    const read = vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    const sources = [A];
    moveOut(sources);
    moveEnded(sources);
    await settle();
    const ended = { gets: gets.map((g) => g.path), said: said(), reads: read.mock.calls.length };
    await answerGet("present");
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    lastDocSocket().deliver(hello(), resume(1, L1));
    await settle();

    expect({ ended, said: said(), reads: read.mock.calls.length }).toEqual({
      ended: { gets: [A], said: CHECKING, reads: 0 },
      said: { checking: false, unchecked: false, missing: false, stop: null, pageMissing: null },
      reads: 0,
    });
  });

  test("a removal heard while this page's own move takes the path away asks nothing until that move ends, and is then checked", async () => {
    await pumped();
    const sources = ["notes"];
    moveOut(sources);
    lastDocSocket().deliver({ type: "removed" });
    await settle();
    await vi.advanceTimersByTimeAsync(60_000);
    const during = { gets: gets.length, sockets: docSockets.length, said: said() };
    moveEnded(sources);
    await settle();
    const after = { gets: gets.map((g) => g.path), said: said() };
    await answerGet("absent");
    await refuseFresh();

    expect({ during, after, said: said() }).toEqual({
      during: { gets: 0, sockets: 1, said: CHECKING },
      after: { gets: [A], said: CHECKING },
      said: MISSING,
    });
  });
});

describe("the end of this page's own move", () => {
  test("leaves a tab whose pump follows its file, and one whose pump stopped unverified, alone: no read, no GET, nothing marked", async () => {
    resetLayout([blank(TAB, A), blank(OTHER, A2)]);
    await load(TAB, "hello\n");
    await load(OTHER, "other\n");
    await settle();
    const [first, second] = docSockets.slice(-2);
    for (const s of [first!, second!]) s.deliver(hello(), resume(1, L1));
    await settle();
    const following = first!.param("path") === A ? first! : second!;
    const stopping = following === first ? second! : first!;
    following.deliver(moved(A, B, false));
    stopping.deliver(errorFrame("move-unverified"));
    await settle();
    const read = vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    const sources = ["notes"];

    moveOut(sources);
    moveEnded(sources);
    await settle();

    expect({
      reads: read.mock.calls.length,
      gets: gets.length,
      following: pumpFor(TAB)?.following()?.phase,
      tab: said(TAB),
      other: { ...said(OTHER), unverified: replicaReadingOf(readTab(OTHER)!)?.unverified },
    }).toEqual({
      reads: 0,
      gets: 0,
      following: "old-path",
      tab: { checking: false, unchecked: false, missing: false, stop: null, pageMissing: null },
      other: { checking: false, unchecked: false, missing: false, stop: "moved", pageMissing: null, unverified: true },
    });
  });
});

describe("Save here", () => {
  test("is refused while the check is unresolved, also over a mark the page set, and opens once the check proves the file gone", async () => {
    await pumped();
    expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
    await settle();
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);
    vi.spyOn(api, "readStream").mockImplementation(() => new Promise(() => {}));
    lastDocSocket().deliver({ type: "removed" });
    await settle();

    const removedSave = saveMissingReplicaHere(TAB);
    await settle();
    expect(create.mock.calls).toEqual([]);
    const removed = await removedSave;
    readTab(TAB)!.fileMissing = { path: A, fragment: null };
    const markedSave = saveMissingReplicaHere(TAB);
    await settle();
    expect(create.mock.calls).toEqual([]);
    const marked = await markedSave;
    const refused = { creates: create.mock.calls.length, said: { ...said(), pageMissing: null } };
    readTab(TAB)!.fileMissing = null;
    await answerGet("absent");
    await refuseFresh();
    void saveMissingReplicaHere(TAB);
    await settle();

    expect({ removed, marked, refused, creates: create.mock.calls }).toEqual({
      removed: { kind: "refused", why: "moving" },
      marked: { kind: "refused", why: "moving" },
      refused: { creates: 0, said: CHECKING },
      creates: [[A, false, "hello!\n"]],
    });
  });
});

describe("a Reload whose read finds no file under a pump a move stopped", () => {
  const stops: [string, unknown][] = [
    ["the server could not verify a move outside a follow", errorFrame("move-unverified")],
    ["a malformed moved frame", { ...moved(A, B, false), intent_id: "not-an-intent" }],
  ];

  test.each(stops)("after %s: nothing is marked, the stop, its reading, the text and its copy stay, and Save here is refused as moving with no create", async (_, frame) => {
    await pumped();
    expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
    await settle();
    lastDocSocket().deliver(frame);
    await settle();
    const reading = () => ({ ...said(), unverified: replicaReadingOf(readTab(TAB)!)?.unverified === true });
    const stopped = reading();
    vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(404, "not found"));
    const create = vi.spyOn(api, "create").mockResolvedValue(undefined);

    const reload = forceReloadFromDisk(TAB);
    await settle();
    const asked = confirmState.open;
    resolveConfirm(true);
    await reload;
    await settle();
    const reloaded = { said: reading(), error: readTab(TAB)!.error, text: readTab(TAB)!.content, copy: storedCopyText(A) };
    const save = await saveMissingReplicaHere(TAB);
    await settle();

    expect(stopped.stop).toBe("moved");
    expect({ asked, reloaded, save, creates: create.mock.calls, gets: gets.length }).toEqual({
      asked: true,
      reloaded: { said: stopped, error: null, text: "hello!\n", copy: "hello!\n" },
      save: { kind: "refused", why: "moving" },
      creates: [],
      gets: 0,
    });
  });
});

describe("a pumped tab its pump followed to a new path", () => {
  test("checks a later removal at the new path, and marks it missing on the 404 there", async () => {
    await pumped();
    lastDocSocket().deliver(moved(A, B, false));
    await settle();
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    lastDocSocket().deliver(hello(), moved(A, B, true));
    await settle();
    const probe = lastDocSocket();
    probe.deliver(hello(), resume(1, L1));
    await settle();
    const followed = readTab(TAB)!.path;

    probe.deliver({ type: "removed" });
    await settle();
    const asked = gets.map((g) => g.path);
    await answerGet("absent");
    const freshAt = await refuseFresh();

    expect({ followed, asked, freshAt, said: said() }).toEqual({ followed: B, asked: [B], freshAt: B, said: MISSING });
  });
});

/// A move this page asked for of `sources`, sent with the tabs at or under them captured; ended at the test's end unless `endMove` ends it first.
function sendMove(sources: string[]): OwnMove {
  const move = issueOwnMove(sources);
  sent.push(move);
  return move;
}

/// The answer of `move` says `evidence` of its source `from`, and the move ends.
function endMove(move: OwnMove, from: string, evidence: SourceEvidence): void {
  answerOwnMove(move, from, evidence);
  sent = sent.filter((m) => m !== move);
  endOwnMove(move);
}

/// The document route of a test's page: a socket, or the sync route alone where no socket opens. `answer` answers the newest attempt with `frames`, `at` names the path it went to, and `removed` has the server say over the route that the live tab's file is gone.
interface Route {
  answer(...frames: unknown[]): Promise<void>;
  at(): string | null;
  attempts(): number;
  removed(): Promise<void>;
}

const socketRoute: Route = {
  answer: async (...frames) => {
    lastDocSocket().deliver(...frames);
    await settle();
  },
  at: () => lastDocSocket().param("path"),
  attempts: () => docSockets.length,
  removed: async () => {
    lastDocSocket().deliver({ type: "removed" });
    await settle();
  },
};

/// The sync route alone: every document socket fails to open, and each exchange waits for the test to answer it.
function syncRoute(): Route {
  const syncs: { path: unknown; answer(frames: unknown[]): void }[] = [];
  setSocketFactory((url) => {
    if (new URL(url).pathname.endsWith("/api/doc/ws")) throw new Error("no sockets here");
    return new DocSocket(url) as unknown as WebSocket;
  });
  vi.spyOn(api, "docSync").mockImplementation((body) =>
    new Promise((resolve) => syncs.push({ path: (body as { path?: unknown }).path, answer: (frames) => resolve({ status: 200, body: { frames } }) })),
  );
  const last = () => syncs[syncs.length - 1] ?? expect.fail("no exchange was sent");
  const answer = async (...frames: unknown[]) => {
    last().answer(frames);
    await settle();
  };
  return {
    answer,
    at: () => last().path as string,
    attempts: () => syncs.length,
    // An exchange goes only with work to carry: an edit's, whose answer says the file is gone.
    removed: async () => {
      expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
      await settle();
      await answer(hello(), resume(1, L1), ...diskState(), { type: "removed" });
    },
  };
}

/// A tab at `A` live over "hello\\n" on `route`.
async function pumpedOver(route: Route): Promise<void> {
  if (route === socketRoute) {
    await pumped();
    return;
  }
  resetLayout([blank(TAB, A)]);
  await load(TAB, "hello\n");
  await settle();
  await route.answer(hello(), resume(1, L1), ...diskState());
}

describe("a move of this page's own sent while the pump's check is under way", () => {
  const variants: [string, () => Route, string, string][] = [
    ["of the file, over a socket", () => socketRoute, A, B],
    ["of the file, over the sync route", syncRoute, A, B],
    ["of its folder, over a socket", () => socketRoute, "notes", "archive"],
    ["of its folder, over the sync route", syncRoute, "notes", "archive"],
  ];

  test.each(variants)("%s, between the GET's 404 and the refusal of the fresh attach it entitled: the refusal proves nothing, the check waits, and the move's durable answer is followed to where the document went", async (_, makeRoute, source, dest) => {
    const route = makeRoute();
    await pumpedOver(route);
    await route.removed();
    await answerGet("absent");
    const fresh = { at: route.at(), attempts: route.attempts() };
    const move = sendMove([source]);
    await settle();
    await route.answer(hello(), errorFrame("attach-failed"));
    const refused = { said: said(), gets: gets.length, attempts: route.attempts() };
    const to = source === A ? dest : `${dest}/a.md`;
    endMove(move, source, { kind: "durable", to: dest, intent: "7a".repeat(16) });
    await settle();
    const lookup = { at: route.at(), following: pumpFor(TAB)?.following()?.phase ?? null, said: said() };
    await route.answer(hello(), moved(A, to, true));
    const probe = route.at();
    await route.answer(hello(), resume(1, L1), ...diskState());

    expect({ fresh: fresh.at, refused, lookup, probe, path: readTab(TAB)!.path, said: said(), gets: gets.length }).toEqual({
      fresh: A,
      refused: { said: CHECKING, gets: 1, attempts: fresh.attempts },
      lookup: { at: A, following: "old-path", said: { ...CHECKING, checking: false } },
      probe: to,
      path: to,
      said: { checking: false, unchecked: false, missing: false, stop: null, pageMissing: null },
      gets: 1,
    });
  });

  test("between the GET's 404 and the answer of the fresh attach, ending before that answer with nothing moved: the answer proves nothing, and the check asks again at the move's end", async () => {
    await pumped();
    scheduleMissingFileCheck(TAB, A);
    await settle();
    await answerGet("absent");
    const fresh = lastDocSocket();
    const move = sendMove([A]);
    endMove(move, A, { kind: "unmoved" });
    await settle();
    const ended = { gets: gets.map((g) => g.path), closed: fresh.closed, said: said() };
    fresh.deliver(hello(), errorFrame("attach-failed"));
    await settle();
    const late = said();
    await answerGet("absent");
    const freshAt = await refuseFresh();

    expect({ ended, late, freshAt, said: said() }).toEqual({
      ended: { gets: [A, A], closed: true, said: CHECKING },
      late: CHECKING,
      freshAt: A,
      said: MISSING,
    });
  });

  test.each(["its GET", "the fresh attach its 404 entitled"])("while %s is out: nothing is asked or dialed while the move is out, a deadline or a retry included, and the check asks again once it ends", async (what) => {
    await pumped();
    scheduleMissingFileCheck(TAB, A);
    await settle();
    if (what !== "its GET") await answerGet("absent");
    const attempts = docSockets.length;
    const move = sendMove([A]);
    await settle();
    if (what === "its GET") await answerGet("absent");
    await vi.advanceTimersByTimeAsync(60_000);
    const during = { sockets: docSockets.length - attempts, gets: gets.length, closed: lastDocSocket().closed, said: said() };
    endMove(move, A, { kind: "unmoved" });
    await settle();

    expect({ during, gets: gets.map((g) => g.path), said: said() }).toEqual({
      during: { sockets: 0, gets: 1, closed: true, said: CHECKING },
      gets: [A, A],
      said: CHECKING,
    });
  });

  test("while the check holds a resume of the fresh attach, ending with nothing moved: the check asks the address again at the move's end, and a removed on that socket after it proves nothing", async () => {
    await pumped();
    scheduleMissingFileCheck(TAB, A);
    await settle();
    await answerGet("absent");
    const fresh = lastDocSocket();
    fresh.deliver(hello(), resume(1, L1));
    await settle();
    const held = said();
    const move = sendMove([A]);
    endMove(move, A, { kind: "unmoved" });
    await settle();
    const ended = { gets: gets.map((g) => g.path), closed: fresh.closed, said: said() };
    fresh.deliver({ type: "removed" });
    await settle();
    const late = { said: said(), gets: gets.length };
    await answerGet("absent");
    const freshAt = await refuseFresh();

    expect({ held, ended, late, freshAt, said: said() }).toEqual({
      held: CHECKING,
      ended: { gets: [A, A], closed: true, said: CHECKING },
      late: { said: CHECKING, gets: 2 },
      freshAt: A,
      said: MISSING,
    });
  });
});

describe("a check that a move of this page's own put off, on a tab whose next load ends installing nothing", () => {
  /// A path no move here takes away.
  const ELSEWHERE = "docs/c.md";
  const SETTLED = { checking: false, unchecked: false, missing: false, stop: null, pageMissing: null };

  /// `TAB` at `A` and `OTHER` at `ELSEWHERE`, each live over its own socket.
  async function twoPumped(): Promise<void> {
    resetLayout([blank(TAB, A), blank(OTHER, ELSEWHERE)]);
    await load(TAB, "hello\n");
    await load(OTHER, "other\n");
    await settle();
    for (const s of docSockets.slice(-2)) s.deliver(hello(), resume(1, L1));
    await settle();
  }

  function socketAt(path: string): DocSocket {
    return docSockets.filter((s) => s.param("path") === path && !s.closed).pop() ?? expect.fail(`no socket open at ${path}`);
  }

  async function failedReload(): Promise<void> {
    vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(500, "offline"));
    await reloadTabFromDisk(TAB);
  }

  const loads: [string, (() => Promise<void>) | null][] = [
    ["after a Reload whose read failed", failedReload],
    ["after a Reload from disk the person confirmed, whose session was gone and whose read failed", async () => {
      const resolve = vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(404, "no session"));
      const read = vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(500, "offline"));
      const reads = read.mock.calls.length;
      const reload = forceReloadFromDisk(TAB);
      await settle();
      if (confirmState.open) resolveConfirm(true);
      await reload;
      expect({ resolves: resolve.mock.calls.length, reads: read.mock.calls.length - reads }).toEqual({ resolves: 1, reads: 1 });
    }],
    ["with no load between", null],
  ];

  test.each(loads)("%s, while the move of its folder is out: the same pump asks at the address once the move ends, and proves the file gone, with no other tab's pump asked", async (_, reload) => {
    await twoPumped();
    const pump = pumpFor(TAB)!;
    const move = sendMove(["notes"]);
    socketAt(A).deliver({ type: "removed" });
    await settle();
    if (reload !== null) await reload();
    await settle();
    const before = { same: pumpFor(TAB) === pump, gets: gets.length, said: said() };
    endMove(move, "notes", { kind: "unmoved" });
    await settle();
    const ended = { gets: gets.map((g) => g.path), said: said() };
    expect({ before, ended }).toEqual({ before: { same: true, gets: 0, said: CHECKING }, ended: { gets: [A], said: CHECKING } });
    await answerGet("absent");
    await refuseFresh();

    expect({ said: said(), other: said(OTHER) }).toEqual({ said: MISSING, other: SETTLED });
  });

  test("after a Reload whose read failed, with a second move out over the path: nothing is asked at the first move's end, and the address is asked once the second ends", async () => {
    await pumped();
    const folder = sendMove(["notes"]);
    const file = sendMove([A]);
    lastDocSocket().deliver({ type: "removed" });
    await settle();
    await failedReload();
    await settle();
    endMove(folder, "notes", { kind: "unmoved" });
    await settle();
    const first = { gets: gets.length, said: said() };
    endMove(file, A, { kind: "unmoved" });
    await settle();

    expect({ first, gets: gets.map((g) => g.path), said: said() }).toEqual({ first: { gets: 0, said: CHECKING }, gets: [A], said: CHECKING });
  });

  test("when the move ends while a Reload reads, and the read then fails: the address is asked at the move's end, and the same pump proves the file gone", async () => {
    await pumped();
    const pump = pumpFor(TAB)!;
    const move = sendMove(["notes"]);
    lastDocSocket().deliver({ type: "removed" });
    await settle();
    let fail!: (e: Error) => void;
    vi.spyOn(api, "readStream").mockImplementation(() => new Promise((_ok, bad) => {
      fail = bad;
    }));
    const reload = reloadTabFromDisk(TAB);
    await settle();
    endMove(move, "notes", { kind: "unmoved" });
    await settle();
    const ended = gets.map((g) => g.path);
    fail(new ApiError(500, "offline"));
    await reload;
    await settle();
    const failed = { same: pumpFor(TAB) === pump, said: said() };
    expect({ ended, failed }).toEqual({ ended: [A], failed: { same: true, said: CHECKING } });
    await answerGet("absent");
    await refuseFresh();

    expect(said()).toEqual(MISSING);
  });
});

describe("the late answer of a move of this page's own that the pump already followed away and back", () => {
  /// The intent of the move that brought the document back.
  const BACK = "bc".repeat(16);
  const SETTLED = { checking: false, unchecked: false, missing: false, stop: null, pageMissing: null };

  /// The answer of a move of `A` to `to` naming one item that moved under `intent`.
  function durable(to: string, intent: string): SourceEvidence {
    return readMoveAnswer(A, to, { items: [{ from: { root: "workspace", path: A }, to: { root: "workspace", path: to }, intent_id: intent }] });
  }

  /// A move of `A` is sent; while it is out the pump hears it live and follows it to `B`, a move under another intent takes the document back to `A`, and the probe of `A` resumes there with no rekey.
  async function wentAndCameBack(): Promise<OwnMove> {
    await pumped();
    const move = sendMove([A]);
    lastDocSocket().deliver(moved(A, B, false));
    await settle();
    await vi.advanceTimersByTimeAsync(ATTACH_RETRY_MIN_MS);
    lastDocSocket().deliver(hello(), moved(A, B, true));
    await settle();
    lastDocSocket().deliver(hello(), { ...moved(B, A, true), intent_id: BACK });
    await settle();
    lastDocSocket().deliver(hello(), resume(1, L1));
    await settle();
    return move;
  }

  test("naming the intent the follow took: no lookup is dialed and nothing is asked at the move's end, the tab stays settled at A, and a Save goes out with its flush", async () => {
    const move = await wentAndCameBack();
    const back = { at: lastDocSocket().param("path"), sockets: docSockets.length, following: pumpFor(TAB)?.following() ?? null, path: readTab(TAB)!.path, said: said() };
    const posts = vi.spyOn(api, "docSync").mockImplementation(() => new Promise(() => {}));

    endMove(move, A, durable(B, "7a".repeat(16)));
    await settle();
    await vi.advanceTimersByTimeAsync(60_000);
    const answered = { sockets: docSockets.length, following: pumpFor(TAB)?.following() ?? null, gets: gets.length, path: readTab(TAB)!.path, said: said() };
    void pumpFor(TAB)!.save();
    await settle();

    expect({ back, answered, posts: posts.mock.calls.map(([body]) => { const { path, flush } = body as { path?: unknown; flush?: unknown }; return { path, flush }; }) }).toEqual({
      back: { at: A, sockets: 4, following: null, path: A, said: SETTLED },
      answered: { sockets: 4, following: null, gets: 0, path: A, said: SETTLED },
      posts: [{ path: A, flush: true }],
    });
  });

  // Green at both: a move sent after the return names an intent no follow took, so its answer is looked up at the path the tab is at.
  test("a newer move of the page's own, answered after it, is still followed: its durable answer looks the document up at A", async () => {
    const first = await wentAndCameBack();
    endMove(first, A, durable(B, "7a".repeat(16)));
    await settle();

    const second = sendMove([A]);
    endMove(second, A, durable(A2, "c3".repeat(16)));
    await settle();

    expect({ following: pumpFor(TAB)?.following() ?? null, at: lastDocSocket().param("path"), path: readTab(TAB)!.path }).toEqual({
      following: { phase: "old-path", target: A, evidence: "provisional" },
      at: A,
      path: A,
    });
  });
});
