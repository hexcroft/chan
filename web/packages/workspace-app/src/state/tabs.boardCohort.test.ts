// @vitest-environment jsdom
//
// A drawing's board that a move this page asks for captures as its request goes out acts on the move's answer through that capture alone: the session that held the board, or none, and the board's client id. A board that opts in to move frames takes the legacy rekey, keeping its id, from an item that moved with no intent recorded, and the session its host takes at the destination resumes that id there; any other word that the item may have moved (a durable intent, an older server's answer with no items, an answer the page cannot stand on, no answer at all) has the board look its file up at the path it is at, with its id and resume=1, on its session or, with none, on its tab life's own socket, and never retargets it. A board stopped for its life while the move is out takes nothing from the answer. A board opened, reopened or reloaded after the send, and one at the destination, are untouched, and a legacy board takes today's rekey with no opt-in. A board in Source whose move gets no answer finds its file gone through its record's own lookup, keeping the typed text and writing nothing. A record's lookup whose first snapshot echoes the board's id admits the life at once, a scene that holds no file included, so a session taken while that scene waits on the no-file rule resumes the id. A key a session of the life keeps claimed after it stopped retrying is the life's work, so the record's lookup snapshot that echoes nothing stops the board rather than running it legacy. Once the record runs the life legacy, its dials opt in to nothing and a move frame on its socket is no word of a move. While the record's echoed lookup snapshot with no file time waits on the no-file rule, a later snapshot on that lookup that names no id at the old path, which a resolution in any window sends to every socket of the file, stands in its place and stops nothing; a lookup dialed after that one was lost is judged by its own first snapshot.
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
  SCENE_BUFFER,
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
  sceneBoardBack,
  sceneBoardLeft,
  sceneSessionFor,
  SCENE_FALLBACK_SETTLE_MS,
  SCENE_FLUSH_TIMEOUT_MS,
  type SceneSession,
} from "./sceneSync.svelte";
import { fileOps } from "./store.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeTab,
  forgetFileChecksForTests,
  holdsUncheckedFileText,
  layout,
  openInPane,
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
/// The moves sent and not yet ended, each ended after its test, a failed one included, so no path stays leaving into the next test.
let unended: { end(): Promise<void> }[];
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
  unended = [];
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
  for (const move of unended.splice(0)) await move.end();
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
type Answer = "older" | "durable" | "null" | "malformed" | "noop" | "lost" | "refused";

/// The server's answer of each kind, for the move of A to B; "lost" fails the request on its way and "refused" answers it 409.
function answerOf(how: Exclude<Answer, "lost" | "refused">): MoveResponse {
  const older: MoveResponse = { renamed: [[A, B]], rewritten: [], conflicts: [] };
  switch (how) {
    case "older":
      return older;
    case "noop":
      return { renamed: [], rewritten: [], conflicts: [], items: [] } as MoveResponse;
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
  const pending = { end: async () => { request!.fail(new ApiError(409, "refused")); await done; } };
  unended.push(pending);
  return {
    answer: async (how) => {
      unended.splice(unended.indexOf(pending), 1);
      if (how === "lost") request!.fail(new TypeError("Failed to fetch"));
      else if (how === "refused") request!.fail(new ApiError(409, "refused"));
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
    expect({ reads: [...reads], missing: readTab(tab.id)?.fileMissing != null }, "the move's end reads nothing and leaves the tab's file to the record's lookup").toEqual({ reads: [], missing: false });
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

/// Whether the tab of `id`, as the layout holds it, is missing its file.
const missing = (id: string) => readTab(id)?.fileMissing != null;

/// The board back on its canvas from Source, its host taking a session for it, with a canvas bound: the session, the canvas and the session's socket, not yet opened.
function backOnCanvas(tab: FileTab): { session: SceneSession; canvas: FakeCanvas; sock: FakeSceneSocket } {
  readTab(tab.id)!.mode = "canvas";
  sceneBoardBack(readTab(tab.id)!);
  const session = acquireSceneSession(readTab(tab.id)!)!;
  const canvas = bindFakeCanvas(session);
  return { session, canvas, sock: lastSceneSocket() };
}

/// The tab closed and a board opened again under its id, a new life of the tab.
async function reopen(tab: FileTab): Promise<FileTab> {
  await closeTab(PANE, tab.id, { force: true });
  const again = boardTab({ id: tab.id, path: tab.path });
  const pane = layout.nodes[PANE] as LeafNode | undefined;
  if (pane === undefined) resetLayout([again], { id: PANE });
  else pane.tabs.push(again);
  expect(readTab(tab.id)?.tabLifetimeId, "fixture: the reopen is another life").not.toBe(tab.tabLifetimeId);
  return readTab(tab.id)!;
}

/// A board taken live whose first dial the server refuses for good: no file to attach.
function refusedAttach(tab: FileTab): FakeSceneSocket {
  const session = acquireSceneSession(readTab(tab.id)!)!;
  bindFakeCanvas(session);
  const sock = lastSceneSocket();
  sock.open();
  sock.hello();
  sock.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
  sock.closeFromServer(1008);
  return sock;
}

describe("a board whose session changed while this page's move is out", () => {
  test.each([
    ["the new session hears that its file went: the tab is missing its file with its text kept", "removed"],
    ["the new session's attach is refused: the old path is read at once, and the tab is missing its file with its text kept", "refused"],
  ] as const)("a board the move captured, back from Source while the move is out so that a new session holds it: %s", async (_case, how) => {
    gone.add(A);
    const tab = installBoard();
    liveBoard(tab);
    const text = readTab(tab.id)?.content;
    const move = await sendMove();
    toSource(tab);
    const { sock } = backOnCanvas(tab);
    sock.open();
    sock.hello();
    if (how === "removed") {
      sock.frame(echoedSnapshot(sock, [sceneElement("there")]));
      sock.frame({ type: "removed" });
    } else {
      sock.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
      sock.closeFromServer(1008);
    }
    await settle();
    const during = { reads: [...reads], missing: missing(tab.id), content: readTab(tab.id)?.content };
    await move.answer("lost");

    expect(during).toEqual({ reads: how === "refused" ? [A] : [], missing: true, content: text });
  });
});

describe("a board reopened at the old path while this page's move is out", () => {
  test("its attach refused with no word that its file went: its read of the old path answers 404 before the move ends, and the tab is missing its file with its text kept", async () => {
    gone.add(A);
    const first = installBoard();
    liveBoard(first);
    const move = await sendMove();
    const again = await reopen(first);
    const text = again.content;
    refusedAttach(again);
    await settle();
    const during = { reads: [...reads], missing: missing(again.id), content: readTab(again.id)?.content };
    await move.answer("lost");

    expect(during).toEqual({ reads: [A], missing: true, content: text });
  });
});

/// Every read of a whole file parked until answered by hand: found, 404, or a failure that says nothing.
function parkReads(): { path: string; answer(how: "found" | "gone" | "failed"): void }[] {
  const parked: { path: string; answer(how: "found" | "gone" | "failed"): void }[] = [];
  vi.mocked(api.read).mockImplementation((path: string) => new Promise<FileResponse>((resolve, reject) => {
    parked.push({
      path,
      answer: (how) => {
        if (how === "found") resolve({ path, content: TYPED, mtime: 1, mtime_ns: "1000000000" } as FileResponse);
        else reject(how === "gone" ? new ApiError(404, `not found: ${path}`) : new ApiError(500, "disk on fire"));
      },
    });
  }));
  return parked;
}

/// What the tab of `id` shows of its file's check: whether it holds text a check has not answered for, and whether it is missing its file.
const checkOf = (id: string) => ({ unchecked: holdsUncheckedFileText(readTab(id)!), missing: missing(id) });

/// The first wait before a check whose read said nothing asks again.
const FIRST_RETRY_MS = 1_000;

describe("a board's refused attach checked under a tab id another life took", () => {
  test("the first life's read still out when the tab is reopened under its id and the new board's attach is refused too: the first read's 404 neither ends the new board's check nor marks the tab, and nothing is asked again for it; the new board's own 404 marks the tab missing (control)", async () => {
    const parked = parkReads();
    const first = installBoard();
    refusedAttach(first);
    const again = await reopen(first);
    refusedAttach(again);
    await settle();
    expect(parked.map((r) => r.path), "fixture: both reads are out").toEqual([A, A]);
    const before = checkOf(again.id);
    parked[0]!.answer("gone");
    await settle();
    const afterFirst = checkOf(again.id);
    vi.advanceTimersByTime(FIRST_RETRY_MS * 4);
    await settle();
    const asked = parked.length;
    parked[1]!.answer("gone");
    await settle();

    expect({ before, afterFirst, asked, afterOwn: checkOf(again.id) }).toEqual({
      before: { unchecked: true, missing: false },
      afterFirst: { unchecked: true, missing: false },
      asked: 2,
      afterOwn: { unchecked: false, missing: true },
    });
  });

  test("the first life's read failing with no 404 before the reopen, its wait to ask again armed: past that wait it reads nothing, and the new board's read failing too asks again after the first wait (control)", async () => {
    const parked = parkReads();
    const first = installBoard();
    refusedAttach(first);
    await settle();
    parked[0]!.answer("failed");
    await settle();
    const again = await reopen(first);
    refusedAttach(again);
    await settle();
    const before = { ...checkOf(again.id), reads: parked.length };
    vi.advanceTimersByTime(FIRST_RETRY_MS);
    await settle();
    const pastFirstWait = { ...checkOf(again.id), reads: parked.length };
    parked[1]!.answer("failed");
    await settle();
    vi.advanceTimersByTime(FIRST_RETRY_MS);
    await settle();

    expect({ before, pastFirstWait, ownRetry: { ...checkOf(again.id), reads: parked.length } }).toEqual({
      before: { unchecked: true, missing: false, reads: 2 },
      pastFirstWait: { unchecked: true, missing: false, reads: 2 },
      ownRetry: { unchecked: true, missing: false, reads: 3 },
    });
  });
});

describe("a board's refused attach checked across a switch to Source and back on the same life", () => {
  /// The board left for Source and back on its canvas, where the new session's first snapshot echoes its id.
  function backAndAdmitted(tab: FileTab): void {
    toSource(tab);
    const { sock } = backOnCanvas(tab);
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [sceneElement("there")]));
    expect(readTab(tab.id)?.doc?.state, "fixture: the new session holds the board").toBe("attached");
  }

  test.each([
    ["answers 404: the tab is not missing its file, and nothing more is read", "gone"],
    ["fails with no 404: nothing is asked again, and the tab is not missing its file", "failed"],
  ] as const)("its read of the old path still out as the board takes a new session: the old read then %s", async (_case, how) => {
    const parked = parkReads();
    const tab = installBoard();
    refusedAttach(tab);
    await settle();
    expect(parked.map((r) => r.path), "fixture: the refusal's read is out").toEqual([A]);
    backAndAdmitted(tab);
    parked[0]!.answer(how);
    await settle();
    vi.advanceTimersByTime(FIRST_RETRY_MS * 4);
    await settle();

    expect({ reads: parked.length, missing: missing(tab.id) }).toEqual({ reads: 1, missing: false });
  });

  test("its read failing with no 404 before the board leaves for Source, its wait to ask again armed: back on its canvas with a new session, past that wait nothing is read and the tab is not missing its file", async () => {
    const parked = parkReads();
    const tab = installBoard();
    refusedAttach(tab);
    await settle();
    parked[0]!.answer("failed");
    await settle();
    backAndAdmitted(tab);
    vi.advanceTimersByTime(FIRST_RETRY_MS * 4);
    await settle();

    expect({ reads: parked.length, missing: missing(tab.id) }).toEqual({ reads: 1, missing: false });
  });

  test("its read of the old path still out as the board leaves for Source with no session taking it: the read's 404 marks the tab missing its file with its text kept (control)", async () => {
    const parked = parkReads();
    const tab = installBoard();
    refusedAttach(tab);
    await settle();
    const text = readTab(tab.id)?.content;
    toSource(tab);
    expect(sceneSessionFor(tab.id), "fixture: no session holds the board").toBeUndefined();
    parked[0]!.answer("gone");
    await settle();

    expect({ reads: parked.length, missing: missing(tab.id), content: readTab(tab.id)?.content }).toEqual({ reads: 1, missing: true, content: text });
  });

  test.each([
    ["its read of the old path still out as the board takes a new session that leaves for Source again, then the old read answers 404: the tab is not missing its file, holds no text left unchecked, and nothing more is read", "gone"],
    ["its read of the old path still out as the board takes a new session that leaves for Source again, then the old read fails with no 404: nothing is asked again, and the tab is not missing its file and holds no text left unchecked", "failed"],
    ["its read failing with no 404, its wait to ask again armed as the board takes a new session that leaves for Source again: past that wait nothing is read, and the tab is not missing its file and holds no text left unchecked", "armed"],
    ["its read of the old path still out as the board takes a new session that still holds it, then the old read answers 404: the tab is not missing its file, and nothing more is read (control)", "held"],
    ["its read of the old path still out as the board leaves for Source with no session taking it, then the read answers 404: the tab is missing its file, and nothing more is read (control)", "only"],
  ] as const)("%s", async (_case, how) => {
    const parked = parkReads();
    const tab = installBoard();
    refusedAttach(tab);
    await settle();
    expect(parked.map((r) => r.path), "fixture: the refusal's read is out").toEqual([A]);
    if (how === "armed") {
      parked[0]!.answer("failed");
      await settle();
    }
    if (how !== "only") backAndAdmitted(tab);
    if (how !== "held") toSource(tab);
    if (how !== "armed") parked[0]!.answer(how === "failed" ? "failed" : "gone");
    await settle();
    vi.advanceTimersByTime(FIRST_RETRY_MS * 4);
    await settle();

    expect({ reads: parked.length, ...checkOf(tab.id) }).toEqual({ reads: 1, missing: how === "only", unchecked: false });
  });
});

describe("a board in Source whose record follows a move while this page's move is out", () => {
  test.each([
    ["a word that its file went", "removed"],
    ["a refused attach", "refused"],
  ] as const)("its push's socket, kept as it left for Source, hears the move on its way, and the record's lookup of the old path meets %s: the tab is not missing and nothing is dialed or read until the move's end, which asks again by a lookup with the board's id, and the same answer then leaves the tab missing its file", async (_case, how) => {
    // A refusal is read at the files route, which finds no file; a word that the file went is the record's alone, the move's end finding a file there.
    if (how === "refused") gone.add(A);
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke", 2)];
    canvas.flushPendingLocal();
    toSource(tab);
    expect(sock.closedByClient, "fixture: the socket stays for the push's answer").toBe(false);
    const move = await sendMove();
    sock.frame({ type: "moved", from: A, to: B, client, intent_id: intent(1), done: false });
    const lookup = nextDial();
    expect(dialOf(lookup)).toEqual(followDial(A, client));
    lookup.open();
    lookup.hello();
    const goneThere = (at: FakeSceneSocket) => {
      if (how === "removed") at.frame({ type: "removed" });
      else at.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
    };
    goneThere(lookup);
    await settle();
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);
    await settle();
    const during = { missing: missing(tab.id), dialed: sceneSockets.length - dials, reads: [...reads] };
    await move.answer("lost");
    const again = lastSceneSocket();
    const asked = { dialed: sceneSockets.length - dials, dial: dialOf(again) };
    again.open();
    again.hello();
    goneThere(again);
    await settle();

    expect({ during, asked, missing: missing(tab.id) })
      .toEqual({ during: { missing: false, dialed: 0, reads: [] }, asked: { dialed: 1, dial: followDial(A, client) }, missing: true });
  });
});

describe("a degraded board whose session held its file's removal for this page's move", () => {
  test.each([
    ["answered with an empty list of items, nothing moved", "noop"],
    ["refused", "refused"],
  ] as const)("the move %s: the old path is not read, and at the move's end the session dials the old path again", async (_case, how) => {
    const tab = installBoard();
    const { session, sock } = liveBoard(tab);
    session.degrade();
    const move = await sendMove();
    sock.frame({ type: "removed" });
    expect(missing(tab.id), "fixture: the word is held for the move").toBe(false);
    const dials = sceneSockets.length;
    await move.answer(how);

    expect({ reads, dialed: sceneSockets.slice(dials).map((s) => dialOf(s).path), missing: missing(tab.id) })
      .toEqual({ reads: [], dialed: [A], missing: false });
  });
});

/// The board picks a background on its canvas, which its session pushes.
function pickRed(canvas: FakeCanvas): void {
  canvas.pendingAppState = { viewBackgroundColor: "#ff0000" };
  canvas.flushPendingLocal();
}

/// Whether a push sent on `sock` carries the red background.
const pushesRed = (sock: FakeSceneSocket) => sock.frames("push").some((f) => (f.appState as Record<string, unknown> | undefined)?.viewBackgroundColor === "#ff0000");

describe("a legacy board around this page's move", () => {
  test("its session hears its file went while the move is out, and the move is answered with an item that moved with no intent recorded: the tab is not missing meanwhile, takes the destination, and the session its host takes there dials it opting in to nothing and pushes the background the board picked (control)", async () => {
    const tab = installBoard();
    const session = legacyBoard(tab);
    const canvas = bindFakeCanvas(session);
    const move = await sendMove();
    pickRed(canvas);
    lastSceneSocket().frame({ type: "removed" });
    const during = missing(tab.id);
    await move.answer("null");
    const place = placeOf(tab);
    hostAcquires(tab);
    const there = lastSceneSocket();
    there.open();
    there.hello();
    there.frame(sceneSnapshot([sceneElement("there")], { path: B }));

    expect({ during, place, dial: dialOf(there), red: pushesRed(there) })
      .toEqual({ during: false, place: { path: B, renames: 1 }, dial: plainDial(B), red: true });
  });

  test("its session hears its file went with no move of this page's: the tab is missing its file with its text kept (control)", async () => {
    const tab = installBoard();
    legacyBoard(tab);
    const text = readTab(tab.id)?.content;
    lastSceneSocket().frame({ type: "removed" });
    await settle();

    expect({ missing: missing(tab.id), content: readTab(tab.id)?.content }).toEqual({ missing: true, content: text });
  });

  test("the server closes its socket while the move is out, and the move is refused: no word that its file went, and the source is dialed again (control)", async () => {
    const tab = installBoard();
    legacyBoard(tab);
    const move = await sendMove();
    lastSceneSocket().closeFromServer(1006);
    const redial = nextDial();
    redial.open();
    redial.hello();
    redial.frame(sceneSnapshot([sceneElement("there")], { path: A }));
    await move.answer("refused");

    expect({ dial: dialOf(redial), missing: missing(tab.id), reads, ...placeOf(tab) })
      .toEqual({ dial: plainDial(A), missing: false, reads: [], path: A, renames: 0 });
  });

  test("its session hears its file went while the move is out, and the move gets no answer: at the move's end the session asks again by a dial of the source (control)", async () => {
    const tab = installBoard();
    legacyBoard(tab);
    const move = await sendMove();
    lastSceneSocket().frame({ type: "removed" });
    const during = missing(tab.id);
    const dials = sceneSockets.length;
    await move.answer("lost");

    expect({ during, dialed: sceneSockets.slice(dials).map(dialOf), reads, ...placeOf(tab) })
      .toEqual({ during: false, dialed: [plainDial(A)], reads: [], path: A, renames: 0 });
  });
});

describe("a board whose push is refused as its file moves", () => {
  test.each([
    ["a legacy board (control)", "legacy"],
    ["an opted-in board, each dial again with its id and resume=1", "opted"],
  ] as const)("%s: while this page's move is out, its stroke's push refused as moving closes the socket and goes back to the board, the next dial meets the busy path and dials again, and the source's snapshot has the stroke pushed again", async (_case, kind) => {
    const tab = installBoard();
    let canvas: FakeCanvas;
    let client: string | null = null;
    if (kind === "legacy") canvas = bindFakeCanvas(legacyBoard(tab));
    else ({ canvas, client } = liveBoard(tab));
    const first = lastSceneSocket();
    const move = await sendMove();
    canvas.pending = [sceneElement("stroke", 2)];
    canvas.flushPendingLocal();
    expect(first.frames("push").length, "fixture: the stroke's push is on the wire").toBe(1);
    first.frame({ type: "error", reason: "moving", message: "moving" });
    const refused = { closed: first.closedByClient, pending: canvas.pending.map((el) => el.id) };
    const busy = nextDial();
    busy.open();
    busy.hello();
    busy.frame({ type: "error", reason: "path-busy", message: "path-busy" });
    busy.closeFromServer(1008);
    const source = nextDial();
    source.open();
    source.hello();
    source.frame(kind === "legacy" ? sceneSnapshot([sceneElement("there")], { path: A }) : echoedSnapshot(source, [sceneElement("there")]));
    const pushedAgain = source.frames("push").some((f) => (f.elements as { id: string }[]).some((el) => el.id === "stroke"));
    await move.answer("refused");
    const dial = kind === "legacy" ? plainDial(A) : followDial(A, client);

    expect({ refused, dials: [dialOf(busy), dialOf(source)], pushedAgain })
      .toEqual({ refused: { closed: true, pending: ["stroke"] }, dials: [dial, dial], pushedAgain: true });
  });
});

describe("a board with no live session whose move's answer has it look its file up", () => {
  /// What the move's end left: the reads of a whole file the page asked for, and whether the tab is missing its file.
  const atEnd = (tab: FileTab) => ({ reads: [...reads], missing: missing(tab.id) });

  test("in Source, the move answered with a durable item: at the move's end nothing is read and the tab is not missing, and the record's lookup answered at Done, then the destination's snapshot, moves the tab there", async () => {
    const tab = installBoard();
    const { client } = liveBoard(tab);
    toSource(tab);
    const move = await sendMove();
    await move.answer("durable");
    const end = atEnd(tab);
    const lookup = nextDial();
    lookup.open();
    lookup.hello();
    lookup.frame({ type: "moved", from: A, to: B, client, intent_id: intent(1), done: true });
    const probe = nextDial();
    probe.open();
    probe.hello();
    probe.frame(echoedSnapshot(probe, [sceneElement("there")]));
    await settle();

    expect({ end, dials: [dialOf(lookup), dialOf(probe)], ...placeOf(tab), reads, missing: missing(tab.id) }).toEqual({
      end: { reads: [], missing: false },
      dials: [followDial(A, client), followDial(B, client)],
      path: B,
      renames: 1,
      reads: [],
      missing: false,
    });
  });

  test("in Source, the move answered by an older server with no items: at the move's end nothing is read and the tab is not missing, and the record's lookup finding the file at the old path leaves the tab there with nothing more dialed or read", async () => {
    const tab = installBoard();
    const { client } = liveBoard(tab);
    toSource(tab);
    const move = await sendMove();
    await move.answer("older");
    const end = atEnd(tab);
    const lookup = nextDial();
    lookup.open();
    lookup.hello();
    lookup.frame(echoedSnapshot(lookup, [sceneElement("there")]));
    await settle();
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);
    await settle();

    expect({ end, lookup: dialOf(lookup), ...placeOf(tab), reads, missing: missing(tab.id), dialed: sceneSockets.length - dials }).toEqual({
      end: { reads: [], missing: false },
      lookup: followDial(A, client),
      path: A,
      renames: 0,
      reads: [],
      missing: false,
      dialed: 0,
    });
  });

  test("in Source, the move's request failing on its way with the file gone: at the move's end nothing is read and the tab is not missing, and the record's lookup refused reads the old path itself, whose 404 leaves the tab missing its file", async () => {
    gone.add(A);
    const tab = installBoard();
    const { client } = liveBoard(tab);
    toSource(tab);
    const move = await sendMove();
    await move.answer("lost");
    const end = atEnd(tab);
    const lookup = nextDial();
    lookup.open();
    lookup.hello();
    await oldPathGone(lookup, "refused");
    await settle();

    expect({ end, lookup: dialOf(lookup), ...placeOf(tab), reads, missing: missing(tab.id) }).toEqual({
      end: { reads: [], missing: false },
      lookup: followDial(A, client),
      path: A,
      renames: 0,
      reads: [A],
      missing: true,
    });
  });

  test("on its canvas with its session degraded, the move answered with a durable item: at the move's end nothing is read and the tab is not missing, and the session's lookup answered at Done, then the destination's snapshot, moves the tab there", async () => {
    const tab = installBoard();
    const { session, client } = liveBoard(tab);
    session.degrade();
    expect(readTab(tab.id)?.doc?.state, "fixture: the session is degraded").toBe("degraded");
    const move = await sendMove();
    await move.answer("durable");
    const end = atEnd(tab);
    const lookup = nextDial();
    lookup.open();
    lookup.hello();
    lookup.frame({ type: "moved", from: A, to: B, client, intent_id: intent(1), done: true });
    const probe = nextDial();
    probe.open();
    probe.hello();
    probe.frame(echoedSnapshot(probe, [sceneElement("there")]));
    await settle();

    expect({ end, dials: [dialOf(lookup), dialOf(probe)], ...placeOf(tab), reads, missing: missing(tab.id) }).toEqual({
      end: { reads: [], missing: false },
      dials: [followDial(A, client), followDial(B, client)],
      path: B,
      renames: 1,
      reads: [],
      missing: false,
    });
  });
});

describe("a board first opened as this page's move is sent, its read still out", () => {
  /// Opens a drawing at the old path in a new tab of the pane on its canvas, its read parked: the tab's id, and the read's answer with the file's text.
  async function openReading(): Promise<{ id: string; install(): Promise<void> }> {
    const parked: (() => void)[] = [];
    vi.spyOn(api, "readStream").mockImplementation((path: string) => new Promise<FileResponse>((resolve) => {
      parked.push(() => resolve({ path, content: SCENE_BUFFER, mtime: 1, mtime_ns: "1000000000", writable: true } as FileResponse));
    }));
    resetLayout([], { id: PANE });
    void openInPane(PANE, A, { mode: "canvas" });
    await settle();
    const opened = (layout.nodes[PANE] as LeafNode).tabs.find((t) => t.kind === "file" && t.path === A);
    expect(opened !== undefined && readTab(opened.id)?.loading, "fixture: the open is reading").toBe(true);
    return {
      id: opened!.id,
      install: async () => {
        parked[0]!();
        await settle();
        expect(readTab(opened!.id)?.loading, "fixture: the open installed").toBe(false);
      },
    };
  }

  test("its install takes the board live and the session hears that its file went while the move is out: the tab is not missing, and the move refused, its end asks again by one dial of the old path with the board's id and reads nothing", async () => {
    const { id, install } = await openReading();
    const move = await sendMove();
    await install();
    const { sock, client } = liveBoard(readTab(id)!);
    sock.frame({ type: "removed" });
    await settle();
    const during = missing(id);
    const dials = sceneSockets.length;
    await move.answer("refused");

    expect({ during, dialed: sceneSockets.slice(dials).map(dialOf), reads, missing: missing(id) })
      .toEqual({ during: false, dialed: [followDial(A, client)], reads: [], missing: false });
  });

  test("its install takes the board live, the person leaves for Source and comes back, and the new session hears that its file went while the move is out: the tab is missing its file at once with its scene kept, and an answer that moved the item with no intent recorded leaves the tab where it is", async () => {
    const { id, install } = await openReading();
    const move = await sendMove();
    await install();
    liveBoard(readTab(id)!);
    toSource(readTab(id)!);
    const { sock } = backOnCanvas(readTab(id)!);
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [sceneElement("there")]));
    const text = readTab(id)?.content;
    sock.frame({ type: "removed" });
    await settle();
    const during = { missing: missing(id), content: readTab(id)?.content };
    await move.answer("null");

    expect({ during, ...placeOf(readTab(id)!) }).toEqual({ during: { missing: true, content: text }, path: A, renames: 0 });
  });
});

describe("a board whose session's lookup of a move on its way is refused while this page's move is out", () => {
  /// The old path refuses the attach of the socket `sock`, and closes it.
  const refuse = (sock: FakeSceneSocket) => {
    sock.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
    sock.closeFromServer(1008);
  };

  test("the session the move captured hears the move on its way and its lookup of the old path is refused: nothing is read and the tab is not missing while the move is out, and the move's end asks again by one lookup with the board's id, whose refusal then reads the old path and leaves the tab missing its file", async () => {
    gone.add(A);
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    const move = await sendMove();
    sock.frame({ type: "moved", from: A, to: B, client, intent_id: intent(1), done: false });
    const lookup = nextDial();
    expect(dialOf(lookup), "fixture: the session looks the old path up").toEqual(followDial(A, client));
    lookup.open();
    lookup.hello();
    refuse(lookup);
    await settle();
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);
    await settle();
    const during = { missing: missing(tab.id), reads: [...reads], dialed: sceneSockets.length - dials };
    await move.answer("lost");
    const again = lastSceneSocket();
    const asked = { dialed: sceneSockets.length - dials, dial: dialOf(again), reads: [...reads] };
    again.open();
    again.hello();
    refuse(again);
    await settle();

    expect({ during, asked, reads, missing: missing(tab.id) }).toEqual({
      during: { missing: false, reads: [], dialed: 0 },
      asked: { dialed: 1, dial: followDial(A, client), reads: [] },
      reads: [A],
      missing: true,
    });
  });

  test("two moves of the file out at once, the first answered with a durable item while the second is out: the session's lookup hears that its file went and its next dial is refused, so the session dials no more, and once the second move is refused the old path is read, whose 404 leaves the tab missing its file (control)", async () => {
    gone.add(A);
    const tab = installBoard();
    const { client } = liveBoard(tab);
    const first = await sendMove();
    const second = await sendMove();
    await first.answer("durable");
    const lookup = nextDial();
    expect(dialOf(lookup), "fixture: the session looks the old path up").toEqual(followDial(A, client));
    lookup.open();
    lookup.hello();
    lookup.frame({ type: "removed" });
    lookup.closeFromServer(1006);
    const redial = nextDial();
    redial.open();
    redial.hello();
    refuse(redial);
    await settle();
    const during = { reads: [...reads], missing: missing(tab.id) };
    const dials = sceneSockets.length;
    await second.answer("refused");

    expect({ during, dialed: sceneSockets.length - dials, reads, missing: missing(tab.id) })
      .toEqual({ during: { reads: [], missing: false }, dialed: 0, reads: [A], missing: true });
  });

  test("a session taken after the send, back from Source, hears the move on its way and its lookup of the old path is refused: the old path is read at once, and the tab is missing its file with its text kept (control)", async () => {
    gone.add(A);
    const tab = installBoard();
    liveBoard(tab);
    toSource(tab);
    const text = readTab(tab.id)?.content;
    const move = await sendMove();
    const { sock } = backOnCanvas(tab);
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [sceneElement("there")]));
    const client = dialOf(sock).client;
    sock.frame({ type: "moved", from: A, to: B, client, intent_id: intent(1), done: false });
    const lookup = nextDial();
    lookup.open();
    lookup.hello();
    refuse(lookup);
    await settle();
    const during = { reads: [...reads], missing: missing(tab.id), content: readTab(tab.id)?.content };
    await move.answer("lost");

    expect(during).toEqual({ reads: [A], missing: true, content: text });
  });

  test("a key picked during the session's lookup, which is refused while the move is out, the move answered with a durable item: the move's end asks again by one lookup with the board's id, whose answer at Done and the destination's snapshot move the tab there, and the session its host takes there pushes the key over the peer's appState", async () => {
    const picked = { viewBackgroundColor: "#111111" };
    const theirs = { viewBackgroundColor: "#eeeeee", gridModeEnabled: true };
    const tab = installBoard();
    const { session, canvas, sock, client } = liveBoard(tab);
    sock.frame({ type: "moved", from: A, to: B, client, intent_id: intent(1), done: false });
    const lookup = nextDial();
    expect(dialOf(lookup), "fixture: the session looks the old path up").toEqual(followDial(A, client));
    lookup.open();
    lookup.hello();
    canvas.pendingAppState = picked;
    canvas.flushPendingLocal();
    expect(session.closeReading().appStateClaim, "fixture: the key is claimed").toBe(true);
    const move = await sendMove();
    refuse(lookup);
    await settle();
    const dials = sceneSockets.length;
    await move.answer("durable");
    const again = lastSceneSocket();
    expect({ dialed: sceneSockets.length - dials, dial: dialOf(again), reads }, "fixture: the move's end asks again by one lookup and reads nothing")
      .toEqual({ dialed: 1, dial: followDial(A, client), reads: [] });
    again.open();
    again.hello();
    again.frame({ type: "moved", from: A, to: B, client, intent_id: intent(1), done: true });
    const probe = nextDial();
    expect(dialOf(probe), "fixture: the record probes the destination").toEqual(followDial(B, client));
    probe.open();
    probe.hello();
    probe.frame(echoedSnapshot(probe, [sceneElement("there")]));
    await settle();
    expect(placeOf(tab), "fixture: the record's probe moves the tab").toEqual({ path: B, renames: 1 });
    const taken = hostAcquires(tab);
    expect(taken, "fixture: the host takes a session at the destination").not.toBeNull();
    const board = bindFakeCanvas(taken!);
    const atB = lastSceneSocket();
    expect(dialOf(atB), "fixture: the session dials the destination with the board's id").toEqual(followDial(B, client));
    atB.open();
    atB.hello();
    atB.frame(echoedSnapshot(atB, [sceneElement("there")], { appState: theirs }));

    expect({ pushed: atB.frames("push").map((f) => f.appState), handed: board.snapshots.at(-1)?.appState })
      .toEqual({ pushed: [{ ...theirs, ...picked }], handed: { ...theirs, ...picked } });
  });
});

describe("a board in Source whose record still follows a move from a path its tab has left", () => {
  const C = "again/b.excalidraw";

  /// The file browser moves B, where the tab is now, to C, the request answered with a durable item, and the move's end waited on.
  async function moveOnDurably(): Promise<void> {
    const done = fileOps.moveTo(B, C);
    await settle();
    const request = moves.at(-1);
    expect(request && [request.from, request.to], "fixture: the move is sent").toEqual([B, C]);
    const moved = { from: { root: "workspace", path: B }, to: { root: "workspace", path: C }, intent_id: intent(2) };
    request!.answer({ renamed: [[B, C]], rewritten: [], conflicts: [], items: [moved] } as MoveResponse);
    await done;
    await settle();
  }

  /// Move time on, up to the longest reconnect backoff, until a socket is dialed past the first `dials`, and hand it back; undefined where none is.
  function dialPast(dials: number): FakeSceneSocket | undefined {
    for (let waited = 0; sceneSockets.length === dials && waited < WS_RECONNECT_BACKOFF_MAX_MS; waited += 50) vi.advanceTimersByTime(50);
    return sceneSockets[dials];
  }

  test("its move's answer lost, so that the record looks the old path up, and the move sent again answered with an item that moved with no intent recorded while that lookup waits: a move of the destination answered with a durable item has the record let the old path's lookup go and look the destination up with the board's id, nothing is read at the move's end and the tab is not missing, and that lookup answered at Done, then the next destination's snapshot, moves the tab there", async () => {
    const tab = installBoard();
    const { client } = liveBoard(tab);
    toSource(tab);
    const lost = await sendMove();
    await lost.answer("lost");
    const stale = nextDial();
    expect(dialOf(stale), "fixture: the record looks the old path up").toEqual(followDial(A, client));
    stale.open();
    stale.hello();
    const again = await sendMove();
    await again.answer("null");
    expect(placeOf(tab), "fixture: the tab took the destination while the record's lookup of the old path waits").toEqual({ path: B, renames: 1 });
    const dials = sceneSockets.length;
    await moveOnDurably();
    const end = { reads: [...reads], missing: missing(tab.id), oldLookupClosed: stale.closedByClient };
    const lookup = dialPast(dials);
    expect(lookup && dialOf(lookup), "the record looks up the path the tab is at").toEqual(followDial(B, client));
    lookup!.open();
    lookup!.hello();
    lookup!.frame({ type: "moved", from: B, to: C, client, intent_id: intent(2), done: true });
    const probe = nextDial();
    probe.open();
    probe.hello();
    probe.frame(echoedSnapshot(probe, [sceneElement("there")]));
    await settle();

    expect({ end, probe: dialOf(probe), ...placeOf(tab), reads, missing: missing(tab.id) }).toEqual({
      end: { reads: [], missing: false, oldLookupClosed: true },
      probe: followDial(C, client),
      path: C,
      renames: 2,
      reads: [],
      missing: false,
    });
  });
});

describe("an opted-in board whose move is answered before its first snapshot", () => {
  /// A board taken live whose first socket is open and greeted, with no snapshot yet: the id it dialed with, that socket and the canvas bound.
  function greetedBoard(tab: FileTab): { client: string | null; sock: FakeSceneSocket; canvas: FakeCanvas } {
    const session = acquireSceneSession(readTab(tab.id)!)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    return { client: dialOf(sock).client, sock, canvas };
  }

  /// The record's lookup of the old path, dialed after the move's end, checked as a follow's with the board's id and greeted.
  function recordLookup(client: string | null): FakeSceneSocket {
    const lookup = nextDial();
    expect(dialOf(lookup), "fixture: the record looks the old path up with the board's id").toEqual(followDial(A, client));
    lookup.open();
    lookup.hello();
    return lookup;
  }

  test.each([
    ["its move answered with a durable item after its hello: its session looks the old path up with the same id and resume=1", "after-hello"],
    ["its move's answer lost on its way after its hello: its session looks the old path up with the same id and resume=1", "lost"],
    ["in Source, its move answered with a durable item and its record's lookup echoed at the old path: back on its canvas, its session dials the old path with the same id and resume=1", "record-abort"],
    ["in Source, its move answered by a server that names no items and its record's lookup echoed at the old path: back on its canvas, its session dials the old path with the same id and resume=1", "older-record-abort"],
    ["in Source, its move answered with a durable item and its record's lookup greeted: back on its canvas, its session takes the lookup over at the old path with the same id and resume=1", "takeover"],
    ["its move answered with an item that moved with no intent recorded after its hello: the session its host takes at the destination dials it with the same id and resume=1", "no-intent"],
    ["its move answered with a durable item after its first snapshot echoed its id: its session looks the old path up with the same id and resume=1 (control)", "echoed"],
  ] as const)("%s", async (_case, how) => {
    const tab = installBoard();
    const { client, sock } = greetedBoard(tab);
    if (how === "echoed") sock.frame(echoedSnapshot(sock, [sceneElement("there")]));
    const inSource = how === "record-abort" || how === "older-record-abort" || how === "takeover";
    if (inSource) toSource(tab);
    const move = await sendMove();
    await move.answer(how === "no-intent" ? "null" : how === "lost" ? "lost" : how === "older-record-abort" ? "older" : "durable");
    let dial: FakeSceneSocket;
    if (how === "no-intent") {
      hostAcquires(tab);
      dial = lastSceneSocket();
    } else if (inSource) {
      const lookup = recordLookup(client);
      if (how !== "takeover") lookup.frame(echoedSnapshot(lookup, [sceneElement("there")]));
      dial = backOnCanvas(tab).sock;
    } else {
      dial = nextDial();
    }

    expect(dialOf(dial)).toEqual(followDial(how === "no-intent" ? B : A, client));
  });

  test("in Source, its move answered with a durable item and its record's lookup echoed at the old path: back on its canvas, a first snapshot that echoes nothing stops the board, and nothing of it is handed to the board", async () => {
    const tab = installBoard();
    const { client } = greetedBoard(tab);
    toSource(tab);
    const move = await sendMove();
    await move.answer("durable");
    const lookup = recordLookup(client);
    lookup.frame(echoedSnapshot(lookup, [sceneElement("there")]));
    const { canvas, sock } = backOnCanvas(tab);
    sock.open();
    sock.hello();
    sock.frame(sceneSnapshot([sceneElement("other")], { path: A }));

    expect({
      handed: canvas.snapshots.some((s) => s.elements.some((el) => el.id === "other")),
      unsaved: readTab(tab.id)?.unresolvedLiveSave === true,
      line: readTab(tab.id)?.saveError != null,
    }).toEqual({ handed: false, unsaved: true, line: true });
  });

  test.each([
    ["in Source, its move answered by a server that names no items and its record's lookup echoed at the old path with no file time: back on its canvas its session dials the old path with the same id and resume=1, and a first snapshot that echoes nothing stops the board with nothing of it handed", "held"],
    ["in Source, its move answered by a server that names no items, its record's lookup echoed at the old path with no file time and a move on its way heard on that lookup: back on its canvas its session dials the old path with the same id and resume=1, and a first snapshot that echoes nothing stops the board with nothing of it handed", "hint"],
    ["in Source, its move answered by a server that names no items and its record's lookup echoed at the old path with a file time: back on its canvas its session dials the old path with the same id and resume=1, and a first snapshot that echoes nothing stops the board with nothing of it handed (control)", "token"],
    ["in Source, its move answered with a durable item and its record's lookup echoed at the old path with no file time: back on its canvas its session dials the old path with the same id and resume=1, and a first snapshot that echoes nothing stops the board with nothing of it handed (control)", "durable"],
  ] as const)("%s", async (_case, how) => {
    const tab = installBoard();
    const { client } = greetedBoard(tab);
    toSource(tab);
    const move = await sendMove();
    await move.answer(how === "durable" ? "durable" : "older");
    const lookup = recordLookup(client);
    lookup.frame(echoedSnapshot(lookup, [], how === "token" ? {} : { mtime_ns: null }));
    if (how === "hint") lookup.frame({ type: "moved", client, from: A, to: B, intent_id: intent(5), done: false });
    const { canvas, sock } = backOnCanvas(tab);
    sock.open();
    sock.hello();
    sock.frame(sceneSnapshot([sceneElement("other")], { path: A }));

    expect({
      dial: dialOf(sock),
      handed: canvas.snapshots.some((s) => s.elements.some((el) => el.id === "other")),
      unsaved: readTab(tab.id)?.unresolvedLiveSave === true,
      line: readTab(tab.id)?.saveError != null,
    }).toEqual({ dial: followDial(A, client), handed: false, unsaved: true, line: true });
  });

  test.each([
    ["then a snapshot naming no id at the old path with a file time on that lookup, as a resolution in any window sends one to every socket of the file: the board does not stop, so the tab shows no save line and does not read unsaved, and back on its canvas its session dials the old path with the same id and resume=1", "fanned"],
    ["and nothing more on that lookup: past the no-file bound the board does not stop, so the tab shows no save line and does not read unsaved, and back on its canvas its session dials the old path with the same id and resume=1 (control)", "none"],
    ["then a snapshot that echoes its id at the old path with a file time on that lookup: the board does not stop, so the tab shows no save line and does not read unsaved, and back on its canvas its session dials the old path with the same id and resume=1 (control)", "echoed"],
  ] as const)("in Source, its move answered by a server that names no items and its record's lookup echoed at the old path with no file time, %s", async (_case, how) => {
    const tab = installBoard();
    const { client } = greetedBoard(tab);
    toSource(tab);
    const move = await sendMove();
    await move.answer("older");
    const lookup = recordLookup(client);
    lookup.frame(echoedSnapshot(lookup, [], { mtime_ns: null }));
    if (how !== "none") lookup.frame(sceneSnapshot([], { path: A, mtime_ns: "1234", ...(how === "echoed" ? { client } : {}) }));
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 2_500);
    const atLookup = { line: readTab(tab.id)?.saveError ?? null, unsaved: readTab(tab.id)?.unresolvedLiveSave === true };
    readTab(tab.id)!.mode = "canvas";
    sceneBoardBack(readTab(tab.id)!);
    const dials = sceneSockets.length;
    hostAcquires(tab);

    expect({ atLookup, dialed: sceneSockets.slice(dials).map(dialOf) }).toEqual({ atLookup: { line: null, unsaved: false }, dialed: [followDial(A, client)] });
  });

  test("in Source, its move answered by a server that names no items and its record's lookup echoed at the old path with no file time, then that lookup lost: the record's next lookup dials the old path with the same id and resume=1, and its first snapshot naming no id at that path stops the board, so the tab reads unsaved with its line (control)", async () => {
    const tab = installBoard();
    const { client } = greetedBoard(tab);
    toSource(tab);
    const move = await sendMove();
    await move.answer("older");
    const lookup = recordLookup(client);
    lookup.frame(echoedSnapshot(lookup, [], { mtime_ns: null }));
    lookup.closeFromServer(1006);
    const next = recordLookup(client);
    next.frame(sceneSnapshot([], { path: A, mtime_ns: "1234" }));
    await settle();

    expect({ unsaved: readTab(tab.id)?.unresolvedLiveSave === true, line: readTab(tab.id)?.saveError != null }).toEqual({ unsaved: true, line: true });
  });

  test.each([
    ["a key picked during its session's lookup after its move was answered by a server that names no items, that lookup refused as too large with the session still registered: its record's lookup snapshot that echoes nothing stops the board, and the tab reads unsaved with a save line", false],
    ["a key picked during its session's lookup after its move was answered by a server that names no items, that lookup refused as too large and the board then left for Source: its record's lookup snapshot that echoes nothing stops the board, and the tab reads unsaved with a save line (control)", true],
  ] as const)("%s", async (_case, left) => {
    const tab = installBoard();
    const { canvas } = greetedBoard(tab);
    const move = await sendMove();
    await move.answer("older");
    const lookup = nextDial();
    const { path, move: optedIn, client, resume } = dialOf(lookup);
    expect({ path, optedIn, resume }, "fixture: the session looks the old path up opting in with an id of its own").toEqual({ path: A, optedIn: "1", resume: null });
    lookup.open();
    lookup.hello();
    canvas.pendingAppState = { viewBackgroundColor: "#ff0000" };
    canvas.flushPendingLocal();
    expect(sceneSessionFor(tab.id)?.closeReading().appStateClaim, "fixture: the key is claimed").toBe(true);
    lookup.frame({ type: "error", reason: "doc-too-large", message: "doc-too-large" });
    if (left) toSource(tab);
    const record = recordLookup(client);
    expect(readTab(tab.id)?.content, "fixture: the tab's text is its saved text").toBe(readTab(tab.id)?.saved);
    record.frame(sceneSnapshot([], { path: A }));
    await settle();

    expect({ unsaved: readTab(tab.id)?.unresolvedLiveSave === true, line: readTab(tab.id)?.saveError != null }).toEqual({ unsaved: true, line: true });
  });

  test.each([
    ["in Source before its first snapshot, its move answered by a server that names no items, and its record's lookup snapshot that echoes nothing with no file time, which runs the board legacy: that lookup lost, the record dials the old path again opting in to nothing", "lost"],
    ["in Source before its first snapshot, its move answered by a server that names no items, and its record's lookup snapshot that echoes nothing with no file time, which runs the board legacy: a move on its way heard on that lookup dials nothing", "hint"],
  ] as const)("%s", async (_case, how) => {
    const tab = installBoard();
    const { client } = greetedBoard(tab);
    toSource(tab);
    const move = await sendMove();
    await move.answer("older");
    const lookup = recordLookup(client);
    const dials = sceneSockets.length;
    lookup.frame(sceneSnapshot([], { path: A, mtime_ns: null }));
    if (how === "hint") lookup.frame({ type: "moved", client, from: A, to: B, intent_id: intent(5), done: false });
    else lookup.closeFromServer(1006);
    vi.advanceTimersByTime(2_000);

    expect(sceneSockets.slice(dials).map(dialOf)).toEqual(how === "lost" ? [plainDial(A)] : []);
  });

  /// A board taken live whose first socket is open with no frame yet: the id it dialed with and the canvas bound.
  function openedBoard(tab: FileTab): { client: string | null; canvas: FakeCanvas } {
    const session = acquireSceneSession(readTab(tab.id)!)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    return { client: dialOf(sock).client, canvas };
  }

  test("its move answered with a durable item after its socket opened and before its hello: its session looks the old path up with the same id and resume=1, and takes the board live once the lookup's snapshot echoes it there", async () => {
    const tab = installBoard();
    const { client, canvas } = openedBoard(tab);
    const move = await sendMove();
    await move.answer("durable");
    const lookup = nextDial();
    lookup.open();
    lookup.hello();
    lookup.frame(echoedSnapshot(lookup, [sceneElement("there")]));

    expect({ lookup: dialOf(lookup), handed: canvas.snapshots.at(-1)?.elements.map((el) => el.id), state: readTab(tab.id)?.doc?.state })
      .toEqual({ lookup: followDial(A, client), handed: ["there"], state: "attached" });
  });

  test("its move answered by a server that names no items after its hello: a lookup snapshot that echoes nothing runs the board legacy, not stopped (regression control)", async () => {
    const tab = installBoard();
    const session = acquireSceneSession(readTab(tab.id)!)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    const move = await sendMove();
    await move.answer("older");
    const lookup = nextDial();
    lookup.open();
    lookup.hello();
    lookup.frame(sceneSnapshot([sceneElement("other")], { path: A }));

    expect({
      path: dialOf(lookup).path,
      handed: canvas.snapshots.at(-1)?.elements.map((el) => el.id),
      state: readTab(tab.id)?.doc?.state,
      unsaved: readTab(tab.id)?.unresolvedLiveSave === true,
      line: readTab(tab.id)?.saveError != null,
    }).toEqual({ path: A, handed: ["other"], state: "attached", unsaved: false, line: false });
  });

  test("in Source before its first snapshot, its move answered by a server that names no items: its record's lookup snapshot that echoes nothing runs the board legacy, not stopped, so a Cmd+S of the text typed in Source writes it once, and back on its canvas the board dials opting in to nothing", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { client } = greetedBoard(tab);
    toSource(tab);
    const move = await sendMove();
    await move.answer("older");
    const lookup = recordLookup(client);
    lookup.frame(sceneSnapshot([sceneElement("there")], { path: A }));
    await settle();
    const atLookup = { unsaved: readTab(tab.id)?.unresolvedLiveSave === true, line: readTab(tab.id)?.saveError != null };
    typeInSource(tab);
    await cmdS(tab);
    readTab(tab.id)!.mode = "canvas";
    sceneBoardBack(readTab(tab.id)!);
    const dials = sceneSockets.length;
    hostAcquires(tab);

    expect({ atLookup, writes: write.mock.calls.map((c) => ({ path: c[0], text: c[1] })), dialed: sceneSockets.slice(dials).map(dialOf) })
      .toEqual({ atLookup: { unsaved: false, line: false }, writes: [{ path: A, text: TYPED }], dialed: [plainDial(A)] });
  });

  test("in Source before its first snapshot, its move answered by a server that names no items, and text typed in Source before its record's lookup snapshot that echoes nothing: that snapshot stops the board, so its stop line shows, a Cmd+S writes nothing, and back on its canvas the board dials nothing (control)", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { client } = greetedBoard(tab);
    toSource(tab);
    const move = await sendMove();
    await move.answer("older");
    const lookup = recordLookup(client);
    typeInSource(tab);
    lookup.frame(sceneSnapshot([sceneElement("there")], { path: A }));
    await settle();
    const atLookup = { unsaved: readTab(tab.id)?.unresolvedLiveSave === true, line: readTab(tab.id)?.saveError != null };
    await cmdS(tab);
    readTab(tab.id)!.mode = "canvas";
    sceneBoardBack(readTab(tab.id)!);
    const dials = sceneSockets.length;
    hostAcquires(tab);

    expect({ atLookup, writes: write.mock.calls.length, dialed: sceneSockets.slice(dials).map(dialOf) })
      .toEqual({ atLookup: { unsaved: true, line: true }, writes: 0, dialed: [] });
  });

  test("in Source before its first snapshot, its move answered with a durable item: its record looks the old path up with the same id and resume=1, and a lookup snapshot that echoes nothing stops the board (control)", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { client } = greetedBoard(tab);
    toSource(tab);
    const move = await sendMove();
    await move.answer("durable");
    const lookup = recordLookup(client);
    lookup.frame(sceneSnapshot([sceneElement("there")], { path: A }));
    await settle();
    typeInSource(tab);
    await cmdS(tab);

    expect({ lookup: dialOf(lookup), unsaved: readTab(tab.id)?.unresolvedLiveSave === true, line: readTab(tab.id)?.saveError != null, writes: write.mock.calls.length })
      .toEqual({ lookup: followDial(A, client), unsaved: true, line: true, writes: 0 });
  });

  test("its move answered with a durable item after its socket opened and before its hello: a second drawing opened later takes a live session and dials", async () => {
    const tab = installBoard();
    openedBoard(tab);
    const move = await sendMove();
    await move.answer("durable");
    await vi.advanceTimersByTimeAsync(1_000);
    const other = installBoard("boards/other.excalidraw");
    const dials = sceneSockets.length;
    const live = acquireSceneSession(readTab(other.id)!);

    expect({ live: live !== null, dialed: sceneSockets.slice(dials).map((s) => dialOf(s).path) }).toEqual({ live: true, dialed: ["boards/other.excalidraw"] });
  });
});
