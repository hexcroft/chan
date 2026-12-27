// @vitest-environment jsdom
//
// A drawing's board that a move this page asks for captures as its request goes out acts on the move's answer through that capture alone: the session that held the board, or none, and the board's client id. A board that opts in to move frames takes the legacy rekey, keeping its id, from an item that moved with no intent recorded, and the session its host takes at the destination resumes that id there; any other word that the item may have moved (a durable intent, an older server's answer with no items, an answer the page cannot stand on, no answer at all) has the board look its file up at the path it is at, with its id and resume=1, on its session or, with none, on its tab life's own socket, and never retargets it. A board stopped for its life while the move is out takes nothing from the answer. A board opened, reopened or reloaded after the send, and one at the destination, are untouched, and a legacy board takes today's rekey with no opt-in. A board in Source whose move gets no answer finds its file gone through its record's own lookup, keeping the typed text and writing nothing.
//
// Through the real tab, store and scene modules, the move's request answered by hand, the scene sockets fakes, on fake time.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import {
  bindFakeCanvas,
  boardTab,
  echoedSnapshot,
  FakeSceneSocket,
  installSceneSockets,
  lastSceneSocket,
  removeSceneSockets,
  SCENE_PATH,
  sceneElement,
  sceneSnapshot,
  sceneSockets,
  type FakeCanvas,
} from "../__tests__/sceneSockets";
import { installRecovery } from "../__tests__/recoveryStorage";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { WS_RECONNECT_BACKOFF_MAX_MS } from "../api/transport";
import type { FileResponse, MoveResponse } from "../api/types";
import { setNotifyHandler } from "./notify.svelte";
import {
  acquireSceneSession,
  releaseSceneSession,
  resetSceneSyncForTests,
  sceneBoardLeft,
  sceneSessionFor,
  SCENE_FALLBACK_SETTLE_MS,
  SCENE_FLUSH_TIMEOUT_MS,
  type SceneSession,
} from "./sceneSync.svelte";
import { fileOps } from "./store.svelte";
import {
  clearRecentlyClosedTabsForTest,
  forgetFileChecksForTests,
  layout,
  reloadTabFromDisk,
  renamesFollowed,
  saveTab,
  scheduleAutosave,
  setTabContentByPerson,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

const PANE = "pane-board-cohort";
const A = SCENE_PATH;
const B = "moved/b.excalidraw";

/// The text typed in Source: a drawing that parses, with an element the board never offered.
const TYPED = JSON.stringify({ type: "excalidraw", version: 2, source: "test", elements: [sceneElement("typed", 3)], appState: {}, files: {} });

/// A move's request the page sent, answered by hand.
type Held = { from: string; to: string; answer(response: MoveResponse): void; fail(reason: unknown): void };

let moves: Held[];
/// Every read of a whole file the page asks for, by path.
let reads: string[];
/// The paths a read finds no file at.
let gone: Set<string>;
let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  localStorage.setItem("chan.docsync", "0");
  localStorage.setItem("chan.scenesync", "1");
  workspace.info = { root: "/w", label: "w" } as never;
  moves = [];
  reads = [];
  gone = new Set();
  setNotifyHandler(() => {});
  installSceneSockets();
  stop = installRecovery();
  vi.spyOn(console, "warn").mockImplementation(() => {});
  vi.spyOn(api, "search").mockResolvedValue([]);
  vi.spyOn(api, "list").mockResolvedValue([]);
  vi.spyOn(api, "move").mockImplementation((from, to) => new Promise((resolve, reject) => {
    moves.push({ from, to, answer: resolve, fail: reject });
  }));
  vi.spyOn(api, "read").mockImplementation(async (path: string) => {
    reads.push(path);
    if (gone.has(path)) throw new ApiError(404, `not found: ${path}`);
    return { path, content: TYPED, mtime: 1, mtime_ns: "1000000000" } as FileResponse;
  });
  resetLayout([]);
});

afterEach(async () => {
  resetSceneSyncForTests();
  removeSceneSockets();
  forgetFileChecksForTests();
  stop();
  setNotifyHandler(() => {});
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
  vi.useRealTimers();
});

/// Let the page's own turns run.
async function settle(): Promise<void> {
  for (let i = 0; i < 40; i += 1) await Promise.resolve();
  flushSync();
  for (let i = 0; i < 40; i += 1) await Promise.resolve();
}

/// A board tab at `path` in the pane, as the layout holds it.
function installBoard(path = A): FileTab {
  const made = boardTab({ path });
  const pane = layout.nodes[PANE] as LeafNode | undefined;
  if (pane === undefined) resetLayout([made], { id: PANE });
  else pane.tabs.push(made);
  return readTab(made.id)!;
}

/// What a dial asked for: the path and the opt-in.
const dialOf = (sock: FakeSceneSocket) => ({
  path: sock.query().get("path"),
  move: sock.query().get("move"),
  client: sock.query().get("client"),
  resume: sock.query().get("resume"),
});

/// A follow's dial at `path`: the board's id with resume=1.
const followDial = (path: string, client: string | null) => ({ path, move: "1", client, resume: "1" });

/// A dial that opts in to nothing, at `path`.
const plainDial = (path: string) => ({ path, move: null, client: null, resume: null });

/// A move's intent id, 32 lowercase hex.
const intent = (n: number) => n.toString(16).padStart(32, "0");

/// Move time on until a socket is dialed after the ones there are now, and hand it back.
function nextDial(): FakeSceneSocket {
  const dials = sceneSockets.length;
  for (let waited = 0; sceneSockets.length === dials && waited < 30_000; waited += 50) vi.advanceTimersByTime(50);
  expect(sceneSockets.length).toBe(dials + 1);
  return lastSceneSocket();
}

/// A board taken live on its first socket, whose first snapshot echoes the id it dialed with, if any.
function liveBoard(tab: FileTab): { session: SceneSession; canvas: FakeCanvas; sock: FakeSceneSocket; client: string | null } {
  const session = acquireSceneSession(readTab(tab.id)!)!;
  const canvas = bindFakeCanvas(session);
  const sock = lastSceneSocket();
  sock.open();
  sock.hello();
  sock.frame(echoedSnapshot(sock, [sceneElement("there")]));
  return { session, canvas, sock, client: dialOf(sock).client };
}

/// A board taken live at a work-free first open whose first snapshot echoes nothing, as an older server answers: the board's life runs as a legacy board.
function legacyBoard(tab: FileTab): SceneSession {
  const session = acquireSceneSession(readTab(tab.id)!)!;
  bindFakeCanvas(session);
  const sock = lastSceneSocket();
  sock.open();
  sock.hello();
  sock.frame(sceneSnapshot([sceneElement("there")], { path: tab.path }));
  return session;
}

/// The board leaves for Source as its host lets it go: at once, its socket kept only for a push's answer.
function toSource(tab: FileTab): void {
  sceneBoardLeft(readTab(tab.id)!);
  readTab(tab.id)!.mode = "source";
  releaseSceneSession(tab.id, { immediate: true, untilAnswered: true });
}

/// The person types a drawing in Source.
function typeInSource(tab: FileTab): void {
  expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
}

/// Every classic write of the tab's text, answered as written.
const spyWrites = () => vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });

/// An autosave of the tab come due.
async function autosave(tab: FileTab): Promise<void> {
  scheduleAutosave(PANE, tab.id);
  await vi.advanceTimersByTimeAsync(1_000);
}

/// A Cmd+S of the tab as the layout holds it, waited on past a save's flush and its settle wait.
async function cmdS(tab: FileTab): Promise<void> {
  const saving = saveTab(readTab(tab.id)!);
  await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);
  await saving;
}

/// An item of an answer: the source and destination, and the intent the server recorded, or null.
const item = (to: string, id: string | null) => ({ from: { root: "workspace", path: A }, to: { root: "workspace", path: to }, intent_id: id });

/// How the move's request is answered.
type Answer = "older" | "durable" | "null" | "malformed" | "lost";

/// The server's answer of each kind, for the move of A to B; "lost" fails the request on its way.
function answerOf(how: Exclude<Answer, "lost">): MoveResponse {
  const older: MoveResponse = { renamed: [[A, B]], rewritten: [], conflicts: [] };
  switch (how) {
    case "older":
      return older;
    case "durable":
      return { ...older, items: [item(B, intent(1))] } as MoveResponse;
    case "null":
      return { ...older, items: [item(B, null)] } as MoveResponse;
    case "malformed":
      return { ...older, items: [item(B, intent(1)), item("other/b.excalidraw", intent(2))] } as MoveResponse;
  }
}

/// The file browser moves A to B: the request is out once this returns, and `answer` answers it and waits for the move's end.
async function sendMove(): Promise<{ answer(how: Answer): Promise<void> }> {
  const done = fileOps.moveTo(A, B);
  await settle();
  const request = moves.at(-1);
  expect(request && [request.from, request.to], "fixture: the move is sent").toEqual([A, B]);
  return {
    answer: async (how) => {
      if (how === "lost") request!.fail(new TypeError("Failed to fetch"));
      else request!.answer(answerOf(how));
      await done;
      await settle();
    },
  };
}

/// The host's acquire for the tab where it is now, as its canvas asks after a rekey.
const hostAcquires = (tab: FileTab) => acquireSceneSession(readTab(tab.id)!);

/// Where the tab is: its path and the renames it followed.
const placeOf = (tab: FileTab) => ({ path: readTab(tab.id)?.path, renames: renamesFollowed(tab.id) });

describe("an opted-in board on its canvas that this page moves", () => {
  test.each([
    ["an older server's answer with no items", "older"],
    ["an answer naming two items", "malformed"],
    ["no answer, its request failing on its way", "lost"],
    ["a durable item", "durable"],
  ] as const)("the move answered with %s: the tab stays at the old path with its renames, and the board's session looks its file up there with its id and resume=1, never at the destination", async (_case, how) => {
    const tab = installBoard();
    const { client } = liveBoard(tab);
    const move = await sendMove();
    const before = sceneSockets.length;
    await move.answer(how);
    const lookup = dialOf(nextDial());
    vi.advanceTimersByTime(10_000);

    expect({ ...placeOf(tab), lookup, atDestination: sceneSockets.slice(before).filter((s) => dialOf(s).path === B).length })
      .toEqual({ path: A, renames: 0, lookup: followDial(A, client), atDestination: 0 });
  });

  test("the move answered with an item that moved with no intent recorded: the tab takes the destination, and the session its host takes there dials it with the same id and resume=1", async () => {
    const tab = installBoard();
    const { client } = liveBoard(tab);
    const move = await sendMove();
    await move.answer("null");
    const place = placeOf(tab);
    hostAcquires(tab);

    expect({ place, dial: dialOf(lastSceneSocket()) }).toEqual({ place: { path: B, renames: 1 }, dial: followDial(B, client) });
  });

  test("a board the server stops while the move is out, unable to verify its id, then the move answered with an item that moved with no intent recorded: the tab stays at the old path and nothing more is dialed", async () => {
    const tab = installBoard();
    const { sock } = liveBoard(tab);
    const move = await sendMove();
    sock.frame({ type: "error", reason: "move-unverified", message: "move-unverified" });
    sock.closeFromServer(1008);
    const dials = sceneSockets.length;
    await move.answer("null");
    hostAcquires(tab);
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);

    expect({ ...placeOf(tab), dialed: sceneSockets.length - dials }).toEqual({ path: A, renames: 0, dialed: 0 });
  });

  test("the move's request failing on its way: one lookup of the old path with the board's id, and at the move's end no read of the old path and no rekey", async () => {
    const tab = installBoard();
    const { client } = liveBoard(tab);
    const move = await sendMove();
    const before = sceneSockets.length;
    await move.answer("lost");
    nextDial();
    await settle();

    expect({ dials: sceneSockets.slice(before).map(dialOf), reads, ...placeOf(tab) })
      .toEqual({ dials: [followDial(A, client)], reads: [], path: A, renames: 0 });
  });
});

describe("a board the move did not capture as it is now", () => {
  /// Where the board is, whether `session` still holds it, and the sockets dialed since `from`.
  const untouched = (tab: FileTab, session: SceneSession, from: number) => ({
    ...placeOf(tab),
    same: sceneSessionFor(tab.id) === session,
    dialed: sceneSockets.length - from,
  });

  test("a board opened at the old path after the send, in place of the one the move captured, is untouched by an answer that moved the item with no intent recorded (control)", async () => {
    const first = installBoard();
    liveBoard(first);
    const move = await sendMove();
    releaseSceneSession(first.id, { immediate: true });
    const pane = layout.nodes[PANE] as LeafNode;
    pane.tabs = pane.tabs.filter((t) => t.id !== first.id);
    const replacement = installBoard();
    const { session } = liveBoard(replacement);
    const from = sceneSockets.length;
    await move.answer("null");
    hostAcquires(replacement);

    expect(untouched(replacement, session, from)).toEqual({ path: A, renames: 0, same: true, dialed: 0 });
  });

  test("a board reopened at the old path under the same tab id after the send is untouched by an answer that moved the item with no intent recorded (control)", async () => {
    const first = installBoard();
    liveBoard(first);
    const move = await sendMove();
    releaseSceneSession(first.id, { immediate: true });
    const pane = layout.nodes[PANE] as LeafNode;
    pane.tabs = pane.tabs.filter((t) => t.id !== first.id);
    const again = boardTab({ id: first.id, path: A });
    pane.tabs.push(again);
    expect(readTab(first.id)?.tabLifetimeId, "fixture: the reopen is another life").not.toBe(first.tabLifetimeId);
    const { session } = liveBoard(readTab(first.id)!);
    const from = sceneSockets.length;
    await move.answer("null");
    hostAcquires(readTab(first.id)!);

    expect(untouched(readTab(first.id)!, session, from)).toEqual({ path: A, renames: 0, same: true, dialed: 0 });
  });

  test("a board reloaded after the send is untouched by an answer that moved the item with no intent recorded (control)", async () => {
    vi.spyOn(api, "readStream").mockImplementation(async (path: string) => ({ path, content: TYPED, mtime: 3, mtime_ns: "3000000000", writable: true }) as FileResponse);
    const tab = installBoard();
    const { session } = liveBoard(tab);
    const move = await sendMove();
    await reloadTabFromDisk(tab.id);
    await settle();
    expect(readTab(tab.id)?.content, "fixture: the reload installed the file's text").toBe(TYPED);
    const from = sceneSockets.length;
    await move.answer("null");

    expect(untouched(tab, session, from)).toEqual({ path: A, renames: 0, same: true, dialed: 0 });
  });

  test("a board at the destination is untouched while the moved board takes the destination (control)", async () => {
    const moved = installBoard();
    liveBoard(moved);
    const there = installBoard(B);
    const { session } = liveBoard(there);
    const move = await sendMove();
    const from = sceneSockets.length;
    await move.answer("null");

    expect({ moved: placeOf(moved), there: { ...placeOf(there), same: sceneSessionFor(there.id) === session }, dialed: sceneSockets.length - from })
      .toEqual({ moved: { path: B, renames: 1 }, there: { path: B, renames: 0, same: true }, dialed: 0 });
  });
});

describe("a legacy board that this page moves", () => {
  test.each([["an older server's answer with no items", "older"], ["an item that moved with no intent recorded", "null"], ["a durable item", "durable"]] as const)(
    "a board whose first snapshot echoed nothing at a work-free first open, the move answered with %s: the tab takes the destination, and the session its host takes there dials it opting in to nothing (control)",
    async (_case, how) => {
      const tab = installBoard();
      legacyBoard(tab);
      const move = await sendMove();
      await move.answer(how);
      const place = placeOf(tab);
      hostAcquires(tab);

      expect({ place, dial: dialOf(lastSceneSocket()) }).toEqual({ place: { path: B, renames: 1 }, dial: plainDial(B) });
    },
  );
});

/// The old path's answer that its file is gone: a snapshot that holds no file, then `removed` within the bound; or a refused attach.
async function oldPathGone(sock: FakeSceneSocket, how: "removed" | "refused"): Promise<void> {
  if (how === "removed") {
    sock.frame(echoedSnapshot(sock, [sceneElement("there")], { mtime_ns: null }));
    vi.advanceTimersByTime(1_000);
    sock.frame({ type: "removed" });
  } else {
    sock.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
    sock.closeFromServer(1008);
  }
  await vi.advanceTimersByTimeAsync(0);
}

describe("a board in Source whose move gets no answer", () => {
  test.each([
    ["a snapshot echoed with no file time, then removed within the bound", "removed"],
    ["a refused attach whose read of the old path answers 404", "refused"],
  ] as const)("text typed in Source, the move's request failing on its way: the record looks the old path up with the board's id and resume=1, which meets %s; the tab is missing its file with the typed text kept, an autosave and a Cmd+S write nothing, and nothing more is dialed", async (_case, how) => {
    const write = spyWrites();
    gone.add(A);
    const tab = installBoard();
    const { client } = liveBoard(tab);
    toSource(tab);
    typeInSource(tab);
    const move = await sendMove();
    await move.answer("lost");
    const lookup = nextDial();
    expect(dialOf(lookup)).toEqual(followDial(A, client));
    lookup.open();
    lookup.hello();
    await oldPathGone(lookup, how);
    await autosave(tab);
    await cmdS(tab);
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);

    expect({ missing: readTab(tab.id)?.fileMissing != null, content: readTab(tab.id)?.content, writes: write.mock.calls.length, dialed: sceneSockets.length - dials })
      .toEqual({ missing: true, content: TYPED, writes: 0, dialed: 0 });
  });
});
