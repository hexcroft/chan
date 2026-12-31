// @vitest-environment jsdom
//
// A board's claims once a write of its tab's text from Source lands. The person picks a background on the board where no push can leave with it (a socket down, an echo not yet in, a degraded session), goes to Source, where the text names another background, and saves it there. A write that lands, or that a live session takes and cannot write to the file while naming the version it holds the text at, covers every claim of the board's that changed before it went out: the board back on its canvas offers none of them, at once or long after, and the background it is handed is the one the text named. A claim changed after the write went out, of the same key or another, is still offered. So is a value waiting behind a push on the wire of a degraded board: one picked before the write went out is dropped from the push that waited, however the board's claim changed since, and a pick made after it is offered once the board's socket is back. One picked after it that waits behind a push on the wire still goes when that push is acked. A write refused as the conflict, or answered with no version, covers nothing, and a Reload that takes the disk's scene with no session gives every claim up. The text is also written once the board's record proves where its file is after a move. A Reload whose read fails installs nothing, and a write that lands after it still covers the claims. A stroke's push that a Reload taking the disk's scene gave up while it was on the wire is not offered again by the board's next session, and a push left in doubt by a lost socket is still judged by the next socket's first snapshot after such a Reload. The clean flush that ends the tab's unsaved mark after a write a session took and could not write ends that write's failure on the save line too, while a later write's failure, in the same words, stays. The socket a board keeps for its push's answer as it leaves for Source still reads the board's terminal answers while it speaks for the tab: a refusal of the board's id, or a first snapshot that does not echo the id and the path dialed, stops the board, and nothing typed in Source is written to that path. A first snapshot there that echoes both answers the socket, with nothing of it taken, so a move on its way heard after it is followed by the board's record with the same id. Only the socket's first snapshot is judged by the echo: a later one, which a resolution in any window sends to every socket of the file naming no id, stops nothing. A greeting there arms no bound on a snapshot, so the Source tab never shows a session again. A Save that waits on the board's flush as its canvas unbinds, its session kept or let go with the release's linger, keeps the line of a board that stopped meanwhile for its life, and writes nothing. One whose board began following a move this page asked for meanwhile says the follow's line, as a fresh Save of that board does, and writes nothing. Text typed in Source waits for the kept socket's answer only while that socket's wait still speaks for the tab: once the board came back and took a session, its next return writes the text at once, however the kept socket ends. A lookup of a move on its way, the session's or the record's, whose first snapshot echoed the board's id with no file time and waits for the removal, takes a later snapshot on it that names no id at the path dialed, which a resolution in any window sends to every socket of the file, as the file's: the board does not stop, and the text typed in Source is written there.
//
// Each write goes through the real files client, which hands it to fetch only while the save still admits it, and fetch is answered by hand. Run as a peer window, on fake time.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setFetchImpl, setGatewayCsrfTokenReader } from "../api/transport";
import type { FileResponse, MoveResponse } from "../api/types";
import {
  bindFakeCanvas,
  boardTab,
  echoedSnapshot,
  FakeSceneSocket,
  installSceneSockets,
  lastSceneSocket,
  removeSceneSockets,
  SCENE_BUFFER,
  SCENE_MTIME,
  sceneElement,
  sceneSnapshot,
  sceneSockets,
  type FakeCanvas,
} from "../__tests__/sceneSockets";
import { readTab, resetLayout } from "../__tests__/tabs";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import {
  acquireSceneSession,
  releaseSceneSession,
  resetSceneSyncForTests,
  sceneBoardBack,
  sceneBoardLeft,
  sceneSessionFor,
  SCENE_FLUSH_TIMEOUT_MS,
  SCENE_SNAPSHOT_TIMEOUT_MS,
  type SceneSession,
  type WireAppState,
  type WireElement,
} from "./sceneSync.svelte";
import { fileOps } from "./store.svelte";
import {
  applyFsWritable,
  BOARD_FOLLOW_REASON,
  BOARD_STOPPED_REASON,
  closeTab,
  conflictDialog,
  DOC_SAVE_SENTENCES,
  forceReloadFromDisk,
  isDirty,
  isLocalUnflushed,
  overwriteConflictedTab,
  reloadConflictedTab,
  reloadTabFromDisk,
  reopenClosedTab,
  saveTabByPerson,
  setTabContent,
  setTabContentByPerson,
  UNRESOLVED_LIVE_PUSH_REASON,
  type FileTab,
} from "./tabs.svelte";

const PANE = "pane-source-write";
const A = "boards/a.excalidraw";
const B = "moved/a.excalidraw";

const WHITE = { viewBackgroundColor: "#ffffff" };
const RED = { viewBackgroundColor: "#ff0000" };
const GREEN = { viewBackgroundColor: "#00ff00" };
const BLUE = { viewBackgroundColor: "#0000ff" };
const GRID = { gridModeEnabled: true };

/// A drawing's text whose appState is `appState`.
const drawing = (appState: WireAppState) => JSON.stringify({ type: "excalidraw", version: 2, source: "test", elements: [], appState, files: {} });

/// The text typed in Source: the background named blue.
const BLUE_TEXT = drawing(BLUE);

/// The disk's text a Reload takes: the background named white.
const DISK_TEXT = drawing(WHITE);

/// How the files route answers a write: its status and body.
type WriteAnswer = { status: number; body: unknown };

/// The write landed.
const WRITTEN: WriteAnswer = { status: 200, body: { mtime: 2, mtime_ns: "2000000000" } };

/// A live session took the write and could not write the file, naming the version it holds the text at.
const UNFLUSHED: WriteAnswer = { status: 503, body: { error: "the file could not be written", code: "write_unflushed", authority_version: 7 } };

/// The same refusal naming no version.
const UNFLUSHED_NO_VERSION: WriteAnswer = { status: 503, body: { error: "the file could not be written", code: "write_unflushed" } };

/// The write conflict, over the disk's side where `disk`.
const conflict = (disk: boolean): WriteAnswer => ({
  status: 409,
  body: { error: "write conflict", code: "write_conflict", current_mtime: 3, current_mtime_ns: "3000000000", current_authority_version: 3, disk_conflicted: disk },
});

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.scenesync", "1");
  installSceneSockets();
  vi.spyOn(console, "warn").mockImplementation(() => {});
  vi.spyOn(api, "read").mockImplementation(async (path: string) => ({ path, content: DISK_TEXT, mtime: 1, mtime_ns: "1000000000" }) as FileResponse);
});

afterEach(() => {
  resetSceneSyncForTests();
  removeSceneSockets();
  setFetchImpl(null);
  setGatewayCsrfTokenReader(null);
  resetLayout([]);
  vi.restoreAllMocks();
  vi.useRealTimers();
  localStorage.clear();
});

/// The files route as fetch reaches it: each write handed to fetch, its path and text, and the file time it names (`tokens`, in the same order), answered with `answer`, or held until `release` where `held`. Any other request is answered empty.
function filesRoute(answer: WriteAnswer, held = false): { puts: { path: string; text: string }[]; tokens: (string | null)[]; release(): void } {
  const puts: { path: string; text: string }[] = [];
  const tokens: (string | null)[] = [];
  const waiting: (() => void)[] = [];
  setFetchImpl(async (input, init) => {
    if (init?.method !== "PUT") return new Response("{}", { status: 200 });
    const url = new URL(input, "http://page.test");
    puts.push({ path: decodeURIComponent(url.pathname.slice(url.pathname.indexOf("/api/fs/") + "/api/fs/".length)), text: String(init.body) });
    tokens.push(url.searchParams.get("expected_mtime_ns"));
    if (held) await new Promise<void>((resolve) => waiting.push(resolve));
    return new Response(JSON.stringify(answer.body), { status: answer.status, headers: { "content-type": "application/json" } });
  });
  return { puts, tokens, release: () => { for (const go of waiting.splice(0)) go(); } };
}

/// A board tab at A in the layout, as the layout holds it.
function installBoard(): FileTab {
  const made = boardTab({ path: A });
  resetLayout([made], { id: PANE });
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

/// A move's intent id, 32 lowercase hex.
const intent = (n: number) => n.toString(16).padStart(32, "0");

/// A scene `moved` as a server that takes a board's opt-in sends it.
const moved = (from: string, to: string, client: string | null, id: string, done: boolean) => ({ type: "moved", from, to, client, intent_id: id, done });

/// Move time on until a socket is dialed after the ones there are now, and hand it back.
function nextDial(): FakeSceneSocket {
  const dials = sceneSockets.length;
  for (let waited = 0; sceneSockets.length === dials && waited < 30_000; waited += 50) vi.advanceTimersByTime(50);
  expect(sceneSockets.length).toBe(dials + 1);
  return lastSceneSocket();
}

/// The socket's dial, checked as a follow's at `path` before it is driven, opened and greeted.
function greetedFollowDial(sock: FakeSceneSocket, path: string, client: string | null): FakeSceneSocket {
  expect(dialOf(sock)).toEqual(followDial(path, client));
  sock.open();
  sock.hello();
  return sock;
}

/// A board at A taken live, its first snapshot echoed with the authority's appState white.
function liveBoard(tab: FileTab): { session: SceneSession; canvas: FakeCanvas; sock: FakeSceneSocket; client: string | null } {
  const session = acquireSceneSession(tab)!;
  const canvas = bindFakeCanvas(session);
  const sock = lastSceneSocket();
  sock.open();
  sock.hello();
  sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
  return { session, canvas, sock, client: dialOf(sock).client };
}

/// The person picks `appState` on the board.
function pick(canvas: FakeCanvas, appState: WireAppState): void {
  canvas.pendingAppState = appState;
  canvas.flushPendingLocal();
}

/// The board leaves for Source as its host lets it go: at once, its socket kept only for a push's answer.
function toSource(tab: FileTab): void {
  sceneBoardLeft(readTab(tab.id)!);
  readTab(tab.id)!.mode = "source";
  releaseSceneSession(tab.id, { immediate: true, untilAnswered: true });
}

/// The person types in Source a text whose background is blue.
function typeBlue(tab: FileTab): void {
  expect(setTabContentByPerson(readTab(tab.id)!, BLUE_TEXT)).toBe("applied");
}

/// A Cmd+S of the tab as the layout holds it, its answer let in.
async function cmdS(tab: FileTab): Promise<void> {
  const saving = saveTabByPerson(readTab(tab.id)!);
  await vi.advanceTimersByTimeAsync(0);
  await saving;
}

/// The board back on its canvas from Source, a session taken and a board bound to it, its socket dialed and not yet open: the board, and the socket.
function boardBack(tab: FileTab): { canvas: FakeCanvas; sock: FakeSceneSocket } {
  readTab(tab.id)!.mode = "canvas";
  sceneBoardBack(readTab(tab.id)!);
  const session = acquireSceneSession(readTab(tab.id)!);
  expect(session, "fixture: the board takes a session").not.toBeNull();
  return { canvas: bindFakeCanvas(session!), sock: lastSceneSocket() };
}

/// The board back on its canvas from Source (`boardBack`), and that session's first snapshot echoed with the authority's appState `held`, holding changes it has not written where `dirty`: the board, and the socket.
function backOnCanvas(tab: FileTab, held: WireAppState, dirty = false): { canvas: FakeCanvas; sock: FakeSceneSocket } {
  const { canvas, sock } = boardBack(tab);
  sock.open();
  sock.hello();
  sock.frame(echoedSnapshot(sock, [], { appState: held, dirty }));
  return { canvas, sock };
}

/// The pushes sent on any socket that carry the red background.
const redPushes = () => sceneSockets.flatMap((s) => s.frames("push"))
  .filter((f) => (f.appState as WireAppState | undefined)?.viewBackgroundColor === RED.viewBackgroundColor).length;

/// What the board shows of the background once it is back: the pushes that carried red and the appState it was last handed.
const endOf = (canvas: FakeCanvas) => ({ redPushes: redPushes(), handed: canvas.snapshots.at(-1)?.appState });

/// The appState of each push sent on `sock`.
const pushedOn = (sock: FakeSceneSocket) => sock.frames("push").map((f) => f.appState);

/// A board picks red while its socket is down and leaves for Source at once, where blue is typed.
function redWhileDownThenSource(tab: FileTab): void {
  const { canvas, sock } = liveBoard(tab);
  sock.closeFromServer(1006);
  pick(canvas, RED);
  toSource(tab);
  typeBlue(tab);
}

/// After a move on its way, red picked on the board's lookup before its echo, then Source with blue typed and a Cmd+S that the follow holds: whether the save line said why, and the record's lookup, checked and greeted, with the board's id.
async function redOnLookupThenSource(tab: FileTab): Promise<{ client: string | null; lookup: FakeSceneSocket; held: boolean }> {
  const { canvas, sock, client } = liveBoard(tab);
  sock.frame(moved(A, B, client, intent(1), false));
  const sessionLookup = greetedFollowDial(nextDial(), A, client);
  pick(canvas, RED);
  expect(sessionLookup.frames("push"), "fixture: no push leaves the lookup before its echo").toEqual([]);
  toSource(tab);
  typeBlue(tab);
  await cmdS(tab);
  const held = readTab(tab.id)?.saveError != null;
  return { client, lookup: greetedFollowDial(nextDial(), A, client), held };
}

/// The record's lookup proves the move (`done`: the lookup answered at Done, then the destination's echoed snapshot) or the abort (an echoed snapshot at the old path with its file time).
function proveOnRecord(lookup: FakeSceneSocket, client: string | null, proof: "done" | "abort"): void {
  if (proof === "abort") {
    lookup.frame(echoedSnapshot(lookup, [], { appState: WHITE }));
    return;
  }
  lookup.frame(moved(A, B, client, intent(1), true));
  const probe = greetedFollowDial(nextDial(), B, client);
  probe.frame(echoedSnapshot(probe, [], { appState: WHITE }));
}

describe("a board's claims once its record proves where its file is and the text typed in Source is written there", () => {
  test.each([
    ["the record's lookup and probe prove the move", "done", B],
    ["the record's lookup is answered at the old path with its file time, the move aborted", "abort", A],
  ] as const)("red picked on the board's lookup after a move on its way, blue typed in Source and its Cmd+S held, then %s: the text is written there once, and back on the canvas no push carries red and the board is handed blue", async (_case, proof, at) => {
    const route = filesRoute(WRITTEN);
    const tab = installBoard();
    const { client, lookup, held } = await redOnLookupThenSource(tab);
    const beforeProof = route.puts.length;
    proveOnRecord(lookup, client, proof);
    await vi.advanceTimersByTimeAsync(1_000);
    const { canvas } = backOnCanvas(tab, BLUE);

    expect({ held, beforeProof, puts: route.puts, path: readTab(tab.id)?.path, ...endOf(canvas) })
      .toEqual({ held: true, beforeProof: 0, puts: [{ path: at, text: BLUE_TEXT }], path: at, redPushes: 0, handed: BLUE });
  });

  test.each([
    ["the record's lookup and probe prove the move", "done"],
    ["the record's lookup is answered at the old path with its file time, the move aborted", "abort"],
  ] as const)("red picked on the board's lookup after a move on its way, blue typed in Source and its Cmd+S held, then %s and the text written there is taken by a session that cannot write the file: back on the canvas no push carries red and the board is handed blue, the save line keeps the failure, and the tab is unsaved until a clean flush", async (_case, proof) => {
    const route = filesRoute(UNFLUSHED);
    const tab = installBoard();
    const { client, lookup } = await redOnLookupThenSource(tab);
    proveOnRecord(lookup, client, proof);
    await vi.advanceTimersByTimeAsync(1_000);
    const { canvas, sock } = backOnCanvas(tab, BLUE, true);
    const failedLine = readTab(tab.id)?.saveError ?? "";
    const unsaved = readTab(tab.id)?.unresolvedLiveSave === true;
    sock.frame({ type: "flush", dirty: false, mtime_ns: "4000000000" });

    expect({ writes: route.puts.length, ...endOf(canvas), failure: failedLine.startsWith("the save request failed ("), unsaved, unsavedAfterFlush: readTab(tab.id)?.unresolvedLiveSave === true })
      .toEqual({ writes: 1, redPushes: 0, handed: BLUE, failure: true, unsaved: true, unsavedAfterFlush: false });
  });
});

describe("a board's claims once a Cmd+S in Source lands, with no move", () => {
  test.each([
    ["written", WRITTEN],
    ["taken by a session that cannot write the file, naming the version it holds", UNFLUSHED],
  ] as const)("red picked while the board's socket is down, Source at once with blue typed and its Cmd+S %s, back on the canvas 100 ms after the switch: no push carries red, and the board is handed blue", async (_case, answer) => {
    const route = filesRoute(answer);
    const tab = installBoard();
    redWhileDownThenSource(tab);
    await cmdS(tab);
    await vi.advanceTimersByTimeAsync(100);
    const { canvas } = backOnCanvas(tab, BLUE);

    expect({ puts: route.puts, ...endOf(canvas) }).toEqual({ puts: [{ path: A, text: BLUE_TEXT }], redPushes: 0, handed: BLUE });
  });

  test.each([
    ["written, back on the canvas 300 ms after the switch", WRITTEN, 0, 300],
    ["taken by a session that cannot write the file, naming the version it holds, back on the canvas 300 ms after the switch", UNFLUSHED, 0, 300],
    ["made 300 ms after the switch and written", WRITTEN, 300, 0],
  ] as const)("red picked while the board's socket is down, Source with blue typed and its Cmd+S %s: no push carries red, and the board is handed blue (control)", async (_case, answer, before, after) => {
    const route = filesRoute(answer);
    const tab = installBoard();
    redWhileDownThenSource(tab);
    await vi.advanceTimersByTimeAsync(before);
    await cmdS(tab);
    await vi.advanceTimersByTimeAsync(after);
    const { canvas } = backOnCanvas(tab, BLUE);

    expect({ puts: route.puts, ...endOf(canvas) }).toEqual({ puts: [{ path: A, text: BLUE_TEXT }], redPushes: 0, handed: BLUE });
  });
});

describe("a board's claims changed after a save took its text", () => {
  test("a pick while the first write waits for CSRF hydration survives an unflushed answer for the earlier text", async () => {
    const route = filesRoute(UNFLUSHED);
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    session.degrade();
    pick(canvas, RED);
    readTab(tab.id)!.content = BLUE_TEXT;
    let hydrate!: (token: string) => void;
    setGatewayCsrfTokenReader(() => new Promise<string>((resolve) => { hydrate = resolve; }));
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(200);
    expect(route.puts).toEqual([]);
    pick(canvas, GREEN);
    hydrate("ready");
    await saving;
    expect(route.puts).toEqual([{ path: A, text: BLUE_TEXT }]);
    sock.frame({ type: "update", version: 7, elements: [], appState: BLUE });
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: BLUE, version: 7 }));

    expect(pushedOn(next)).toEqual([GREEN]);
  });

  test.each([
    ["green, the same key", GREEN, { ...BLUE, ...GREEN }],
    ["the grid, another key", GRID, { ...BLUE, ...GRID }],
  ] as const)("red picked on a degraded board whose text names blue, its Cmd+S sent and held, then %s picked and the board left for Source; the write lands, and back on the canvas 300 ms after the switch the board offers that pick over blue in one push and nothing of red", async (_case, later, offered) => {
    const route = filesRoute(WRITTEN, true);
    const tab = installBoard();
    const { session, canvas } = liveBoard(tab);
    session.degrade();
    pick(canvas, RED);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    pick(canvas, later);
    toSource(tab);
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    await vi.advanceTimersByTimeAsync(300);
    const { sock } = backOnCanvas(tab, BLUE);

    expect({ pushed: pushedOn(sock), redPushes: redPushes() }).toEqual({ pushed: [offered], redPushes: 0 });
  });

  test.each([
    ["green, the same key", GREEN, { ...BLUE, ...GREEN }],
    ["the grid, another key", GRID, { ...BLUE, ...GRID }],
  ] as const)("red picked on a degraded board whose text names blue, its Cmd+S sent and held, then %s picked and the board left for Source; the write is taken by a session that cannot write the file, naming the version it holds, and back on the canvas 300 ms after the switch the board offers that pick over blue in one push and nothing of red, the save line keeps the failure and the tab reads unsaved (control)", async (_case, later, offered) => {
    const route = filesRoute(UNFLUSHED, true);
    const tab = installBoard();
    const { session, canvas } = liveBoard(tab);
    session.degrade();
    pick(canvas, RED);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    pick(canvas, later);
    toSource(tab);
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    await vi.advanceTimersByTimeAsync(300);
    const { sock } = backOnCanvas(tab, BLUE, true);

    expect({ pushed: pushedOn(sock), redPushes: redPushes(), failure: saysSaveFailed(tab), unsaved: markedUnsaved(tab) })
      .toEqual({ pushed: [offered], redPushes: 0, failure: true, unsaved: true });
  });
});

describe("a degraded board's claims once a write of its text is answered while its session stays", () => {
  test.each([
    ["written, its session dialing again as a save that lands has it", "green, the same key", " (control)", WRITTEN, GREEN, { ...BLUE, ...GREEN }],
    ["written, its session dialing again as a save that lands has it", "the grid, another key", "", WRITTEN, GRID, { ...BLUE, ...GRID }],
    ["taken by a session that cannot write the file, naming the version it holds, its socket then lost", "green, the same key", " (control)", UNFLUSHED, GREEN, { ...BLUE, ...GREEN }],
    ["taken by a session that cannot write the file, naming the version it holds, its socket then lost", "the grid, another key", "", UNFLUSHED, GRID, { ...BLUE, ...GRID }],
  ] as const)("red picked on a degraded board whose text names blue, its Cmd+S sent and held, then %s; %s picked before the answer: once the session's next snapshot names blue it offers that pick over blue and nothing of red%s", async (_answered, _later, _control, answer, later, offered) => {
    const route = filesRoute(answer, true);
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    session.degrade();
    pick(canvas, RED);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    pick(canvas, later);
    const dials = sceneSockets.length;
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    if (answer === UNFLUSHED) sock.closeFromServer(1006);
    const next = answer === UNFLUSHED ? nextDial() : lastSceneSocket();
    expect({ dialed: sceneSockets.length - dials, live: sceneSessionFor(tab.id) === session }, "fixture: the same session dials again").toEqual({ dialed: 1, live: true });
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: BLUE }));

    expect({ pushed: pushedOn(next), redPushes: redPushes() }).toEqual({ pushed: [offered], redPushes: 0 });
  });

  test("red picked on a degraded board whose socket stays open, its Cmd+S sent and held, then the grid picked; the socket lost and the next one's snapshot in before the answer, so the session offers both picks in one push; then the write lands and that push is acked: the session holds no claim, and a peer's later change of the grid reaches the board (regression control)", async () => {
    const route = filesRoute(WRITTEN, true);
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    session.degrade();
    pick(canvas, RED);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    pick(canvas, GRID);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: WHITE }));
    expect(pushedOn(next), "fixture: the next socket's snapshot has the session offer both picks").toEqual([{ ...WHITE, ...RED, ...GRID }]);
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    next.frame({ type: "push-ok", changed: true, version: 2 });
    next.frame({ type: "update", version: 3, elements: [], appState: { ...BLUE, gridModeEnabled: false } });

    expect({ claimed: session.closeReading().appStateClaim, handed: canvas.updates.at(-1)?.appState })
      .toEqual({ claimed: false, handed: { ...BLUE, gridModeEnabled: false } });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, its Cmd+S of a text that names blue sent and taken by a session that cannot write the file, naming the version it holds, as the authority's update names blue, then the stroke's push acked: the push that waited, left with nothing of this window's, sends nothing, and no push carries red", async () => {
    const route = filesRoute(UNFLUSHED, true);
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    pick(canvas, RED);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: the stroke's push is on the wire and red waits behind it")
      .toEqual({ pushed: [undefined], queued: true });
    session.degrade();
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    sock.frame({ type: "update", version: 3, elements: [], appState: BLUE });
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    sock.frame({ type: "push-ok", changed: true, version: 4 });

    expect({ pushed: pushedOn(sock), redPushes: redPushes(), claimed: session.closeReading().appStateClaim })
      .toEqual({ pushed: [undefined], redPushes: 0, claimed: false });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded and the grid picked on it, then its Cmd+S of a text that names blue sent and taken by a session that cannot write the file, naming the version it holds, as the authority's update names blue, then the stroke's push acked: the push that waited, left with nothing of this window's, sends nothing, and no push carries red", async () => {
    const route = filesRoute(UNFLUSHED, true);
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    pick(canvas, RED);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: the stroke's push is on the wire and red waits behind it")
      .toEqual({ pushed: [undefined], queued: true });
    session.degrade();
    pick(canvas, GRID);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    sock.frame({ type: "update", version: 3, elements: [], appState: BLUE });
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    sock.frame({ type: "push-ok", changed: true, version: 4 });

    expect({ pushed: pushedOn(sock), redPushes: redPushes(), claimed: session.closeReading().appStateClaim })
      .toEqual({ pushed: [undefined], redPushes: 0, claimed: false });
  });

  test.each([
    ["then its Cmd+S of a text that names blue sent and held, and green, the same key, picked while it is out", "green over blue", "", "after", GREEN, [{ ...BLUE, ...GREEN }]],
    ["then its Cmd+S of a text that names blue sent and held, and the grid, another key, picked while it is out", "the grid over blue", " (control)", "after", GRID, [{ ...BLUE, ...GRID }]],
    ["then green, the same key, picked on it and its Cmd+S of a text that names blue sent and held", "nothing", " (control)", "before", GREEN, []],
  ] as const)("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, %s; the write taken by a session that cannot write the file, naming the version it holds, as the authority's update names blue, then the stroke's push challenged and acked: no push carries red, and once the socket is lost the next one's snapshot has the session offer %s%s", async (_setup, _offer, _control, when, later, offered) => {
    const route = filesRoute(UNFLUSHED, true);
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    pick(canvas, RED);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: the stroke's push is on the wire and red waits behind it")
      .toEqual({ pushed: [undefined], queued: true });
    session.degrade();
    if (when === "before") pick(canvas, later);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    if (when === "after") pick(canvas, later);
    sock.frame({ type: "update", version: 7, elements: [], appState: BLUE });
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    sock.frame({ type: "retry-push", replace: "7" });
    sock.frame({ type: "push-ok", changed: true, version: 8 });
    const acked = pushedOn(sock);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: BLUE }));

    expect({ acked, redPushes: redPushes(), offered: pushedOn(next) }).toEqual({ acked: [undefined, undefined], redPushes: 0, offered });
  });

  test("a degraded board's Cmd+S of a text that names blue sent and held, its socket lost and the next one's snapshot in before the answer; a stroke's push on that socket, then green picked, which waits behind it; the session degraded again and the grid picked on it; the write taken by a session that cannot write the file, naming the version it holds, as the authority's update names blue, then the stroke's push acked: the push that waited carries green over blue, and once it is acked and the socket lost the next one's snapshot has the session offer green and the grid over blue (control)", async () => {
    const route = filesRoute(UNFLUSHED, true);
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    session.degrade();
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    sock.closeFromServer(1006);
    const wire = nextDial();
    wire.open();
    wire.hello();
    wire.frame(echoedSnapshot(wire, [], { appState: WHITE }));
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    pick(canvas, GREEN);
    expect({ pushed: pushedOn(wire), queued: session.closeReading().queued }, "fixture: the stroke's push is on the wire and green waits behind it")
      .toEqual({ pushed: [undefined], queued: true });
    session.degrade();
    pick(canvas, GRID);
    wire.frame({ type: "update", version: 7, elements: [], appState: BLUE });
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    wire.frame({ type: "push-ok", changed: true, version: 8 });
    const drained = pushedOn(wire);
    wire.frame({ type: "push-ok", changed: true, version: 9 });
    wire.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: BLUE }));

    expect({ drained, offered: pushedOn(next) }).toEqual({ drained: [undefined, { ...BLUE, ...GREEN }], offered: [{ ...BLUE, ...GREEN, ...GRID }] });
  });

  test("red picked on a degraded board, its Cmd+S of a text that names blue sent and held, then the grid picked; the socket lost and the next one's snapshot in before the answer, so the session offers both picks in one push; then the write taken by a session that cannot write the file, naming the version it holds, as the authority's update names blue, and that socket lost too: the next one's snapshot has the session offer the grid over blue and nothing of red (control)", async () => {
    const route = filesRoute(UNFLUSHED, true);
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    session.degrade();
    pick(canvas, RED);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    pick(canvas, GRID);
    sock.closeFromServer(1006);
    const wire = nextDial();
    wire.open();
    wire.hello();
    wire.frame(echoedSnapshot(wire, [], { appState: WHITE }));
    expect(pushedOn(wire), "fixture: the next socket's snapshot has the session offer both picks").toEqual([{ ...WHITE, ...RED, ...GRID }]);
    wire.frame({ type: "update", version: 7, elements: [], appState: BLUE });
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    wire.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: BLUE }));

    expect(pushedOn(next)).toEqual([{ ...BLUE, ...GRID }]);
  });

  test("a stroke's push on the wire of a live board, then a second stroke and red picked, which wait behind it; the session degraded, its Cmd+S of a text that names blue sent and taken by a session that cannot write the file, naming the version it holds, as the authority's update names blue, then the stroke's push acked: the push that waited sends the second stroke with no appState, and no push carries red (control)", async () => {
    const route = filesRoute(UNFLUSHED, true);
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    canvas.pending = [sceneElement("second")];
    pick(canvas, RED);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: the stroke's push is on the wire and the second stroke and red wait behind it")
      .toEqual({ pushed: [undefined], queued: true });
    session.degrade();
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    sock.frame({ type: "update", version: 3, elements: [], appState: BLUE });
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    sock.frame({ type: "push-ok", changed: true, version: 4 });
    const drained = (sock.frames("push")[1]?.elements as WireElement[] | undefined)?.map((el) => el.id);

    expect({ pushed: pushedOn(sock), drained, redPushes: redPushes() }).toEqual({ pushed: [undefined, undefined], drained: ["second"], redPushes: 0 });
  });

  /// A stroke's push on the wire of a live board, red picked to wait behind it, then the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; where `flip`, the tab turned read only and writable again as its host reports it; the authority's snapshot naming white heals the session, and `later` is picked where it names one; then the authority's update names blue and the write is taken by a session that cannot write the file, naming the version it holds: the board's socket.
  async function readOnlyAndBackWhileWriteHeld(tab: FileTab, flip: boolean, later: WireAppState | null): Promise<FakeSceneSocket> {
    const route = filesRoute(UNFLUSHED, true);
    const { session, canvas, sock } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    pick(canvas, RED);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: the stroke's push is on the wire and red waits behind it")
      .toEqual({ pushed: [undefined], queued: true });
    session.degrade();
    pick(canvas, BLUE);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    if (flip) {
      applyFsWritable(tab.id, false);
      session.tabTurnedReadOnly();
      expect(session.closeReading().appStateClaim, "fixture: the read-only turn ends the session's claim").toBe(false);
      applyFsWritable(tab.id, true);
    }
    sock.frame(sceneSnapshot([], { path: A, appState: WHITE, version: 6 }));
    if (later !== null) pick(canvas, later);
    sock.frame({ type: "update", version: 7, elements: [], appState: BLUE });
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    expect(readTab(tab.id)!.saved, "fixture: the write is taken").toBe(BLUE_TEXT);
    return sock;
  }

  test.each([
    ["the tab turned read only and writable again", "the grid picked", "blue with the grid", "", true, GRID, [{ ...BLUE, ...GRID }]],
    ["the tab left writable", "the grid picked", "blue with the grid", " (control)", false, GRID, [{ ...BLUE, ...GRID }]],
    ["the tab turned read only and writable again", "nothing picked", "nothing", " (control)", true, null, []],
    ["the tab turned read only and writable again", "green picked", "blue with green", " (control)", true, GREEN, [{ ...BLUE, ...GREEN }]],
  ] as const)("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; %s, the authority's snapshot healing the session and %s; the write taken by a session that cannot write the file, naming the version it holds, as the authority's update names blue, then the stroke's push challenged and acked: the push that waited sends %s, and no push carries red%s", async (_turn, _picked, _sent, _control, flip, later, drained) => {
    const tab = installBoard();
    const sock = await readOnlyAndBackWhileWriteHeld(tab, flip, later);
    sock.frame({ type: "retry-push", replace: "7" });
    sock.frame({ type: "push-ok", changed: true, version: 8 });

    expect({ pushed: pushedOn(sock), redPushes: redPushes() }).toEqual({ pushed: [undefined, undefined, ...drained], redPushes: 0 });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the tab turned read only and writable again, the authority's snapshot healing the session and the grid picked; the write taken by a session that cannot write the file, naming the version it holds, as the authority's update names blue, then the socket lost before the stroke's push is acked: the next socket's snapshot has the session offer blue with the grid, and no push carries red", async () => {
    const tab = installBoard();
    const sock = await readOnlyAndBackWhileWriteHeld(tab, true, GRID);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: BLUE, version: 7 }));

    expect({ offered: pushedOn(next), redPushes: redPushes() }).toEqual({ offered: [{ ...BLUE, ...GRID }], redPushes: 0 });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the authority's snapshot healing the session and green picked, which waits behind the stroke's push, then the tab turned read only and writable again and the grid picked; the write taken by a session that cannot write the file, naming the version it holds, as the authority's update names blue, then the stroke's push challenged and acked: the push that waited sends green and the grid over blue, and no push carries red (control)", async () => {
    const route = filesRoute(UNFLUSHED, true);
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    pick(canvas, RED);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: the stroke's push is on the wire and red waits behind it")
      .toEqual({ pushed: [undefined], queued: true });
    session.degrade();
    pick(canvas, BLUE);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    sock.frame(sceneSnapshot([], { path: A, appState: WHITE, version: 6 }));
    pick(canvas, GREEN);
    applyFsWritable(tab.id, false);
    session.tabTurnedReadOnly();
    expect(session.closeReading().appStateClaim, "fixture: the read-only turn ends the session's claim").toBe(false);
    applyFsWritable(tab.id, true);
    pick(canvas, GRID);
    sock.frame({ type: "update", version: 7, elements: [], appState: BLUE });
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    expect(readTab(tab.id)!.saved, "fixture: the write is taken").toBe(BLUE_TEXT);
    sock.frame({ type: "retry-push", replace: "7" });
    sock.frame({ type: "push-ok", changed: true, version: 8 });

    expect({ pushed: pushedOn(sock), redPushes: redPushes() }).toEqual({ pushed: [undefined, undefined, { ...BLUE, ...GREEN, ...GRID }], redPushes: 0 });
  });
});

describe("the background a board shows once a write of its text covers a pick that waited behind a stroke", () => {
  /// The tab turned read only and writable again, as its host reports it.
  function turnReadOnlyAndBack(tab: FileTab, session: SceneSession): void {
    applyFsWritable(tab.id, false);
    session.tabTurnedReadOnly();
    applyFsWritable(tab.id, true);
  }

  /// A stroke's push on the wire of a live board, red picked to wait behind it, then the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held by a files route that answers it as taken by a session that cannot write the file, naming version 7: the board, its socket, and the write's answer let in, which ends the save.
  async function blueHeldOverQueuedRed(tab: FileTab): Promise<{ session: SceneSession; canvas: FakeCanvas; sock: FakeSceneSocket; answer(): Promise<void> }> {
    const route = filesRoute(UNFLUSHED, true);
    const { session, canvas, sock } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    pick(canvas, RED);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: the stroke's push is on the wire and red waits behind it")
      .toEqual({ pushed: [undefined], queued: true });
    session.degrade();
    pick(canvas, BLUE);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    return {
      session,
      canvas,
      sock,
      async answer() {
        route.release();
        await vi.advanceTimersByTimeAsync(0);
        await saving;
        expect(readTab(tab.id)!.saved, "fixture: the write is taken").toBe(BLUE_TEXT);
      },
    };
  }

  /// The stroke's push challenged and acked, the push that waited acked, and a clean flush.
  function drain(sock: FakeSceneSocket): void {
    sock.frame({ type: "retry-push", replace: "7" });
    sock.frame({ type: "push-ok", changed: true, version: 8 });
    sock.frame({ type: "push-ok", changed: true, version: 9 });
    sock.frame({ type: "flush", dirty: false, version: 9, mtime_ns: "11000" });
  }

  test.each([
    ["the tab turned read only and writable again", ", then the tab turned read only and writable again once more", "", true, true],
    ["the tab turned read only and writable again", "", "", true, false],
    ["the tab left writable", "", " (control)", false, false],
  ] as const)("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; %s, the authority's snapshot healing the session and the grid picked%s; the authority's update names blue before the write is taken by a session that cannot write the file, naming the version it holds, then the pushes are acked and flushed: the push that waited sends blue with the grid, and the board is last handed blue with the grid%s", async (_turn, _again, _control, turn, again) => {
    const tab = installBoard();
    const { session, canvas, sock, answer } = await blueHeldOverQueuedRed(tab);
    if (turn) turnReadOnlyAndBack(tab, session);
    sock.frame(sceneSnapshot([], { path: A, appState: WHITE, version: 6 }));
    pick(canvas, GRID);
    if (again) turnReadOnlyAndBack(tab, session);
    sock.frame({ type: "update", version: 7, elements: [], appState: BLUE });
    await answer();
    drain(sock);

    expect({ sent: pushedOn(sock).slice(2), shown: canvas.updates.at(-1)?.appState }).toEqual({ sent: [{ ...BLUE, ...GRID }], shown: { ...BLUE, ...GRID } });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the tab turned read only and writable again and the grid picked while the session stays degraded; the authority's update names blue before the write is taken by a session that cannot write the file, naming the version it holds: the board is last handed blue with the grid", async () => {
    const tab = installBoard();
    const { session, canvas, sock, answer } = await blueHeldOverQueuedRed(tab);
    turnReadOnlyAndBack(tab, session);
    pick(canvas, GRID);
    sock.frame({ type: "update", version: 7, elements: [], appState: BLUE });
    await answer();

    expect(canvas.updates.at(-1)?.appState).toEqual({ ...BLUE, ...GRID });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the tab turned read only and writable again, the authority's snapshot healing the session and the grid picked; the write taken by a session that cannot write the file, naming the version it holds, before the authority's update names blue: from the answer on the board is handed blue with the grid once, and never white (control)", async () => {
    const tab = installBoard();
    const { session, canvas, sock, answer } = await blueHeldOverQueuedRed(tab);
    turnReadOnlyAndBack(tab, session);
    sock.frame(sceneSnapshot([], { path: A, appState: WHITE, version: 6 }));
    pick(canvas, GRID);
    const handed = canvas.updates.length;
    await answer();
    sock.frame({ type: "update", version: 7, elements: [], appState: BLUE });

    expect(canvas.updates.slice(handed).map((u) => u.appState)).toEqual([{ ...BLUE, ...GRID }]);
  });

  test("red picked on a degraded board that has heard nothing from the authority since, its Cmd+S of a text that names blue sent and held, then the write lands: the board is handed nothing at the answer, and no push carries red (control)", async () => {
    const route = filesRoute(WRITTEN, true);
    const tab = installBoard();
    const { session, canvas } = liveBoard(tab);
    session.degrade();
    pick(canvas, RED);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    const handed = canvas.updates.length;
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;

    expect({ handed: canvas.updates.slice(handed), redPushes: redPushes() }).toEqual({ handed: [], redPushes: 0 });
  });
});

describe("the background a board shows once a write of its text that names the authority's own background covers a pick that waited behind a stroke", () => {
  /// The tab turned read only and writable again, as its host reports it.
  function turnReadOnlyAndBack(tab: FileTab, session: SceneSession): void {
    applyFsWritable(tab.id, false);
    session.tabTurnedReadOnly();
    applyFsWritable(tab.id, true);
  }

  /// A stroke's push on the wire of a live board, red picked to wait behind it, then the session degraded, the authority's own white picked again on it and its Cmd+S of a text that names white sent and held by a files route that answers it as taken by a session that cannot write the file, naming version 7. The tab turns read only and writable again, the authority's snapshot at `healAt` (6 unless named) naming `held` (white unless named) heals the session and hands the board red over it, and the grid is picked where `grid`. The board, its socket, and the write's answer let in, which ends the save.
  async function whiteHeldOverQueuedRed(tab: FileTab, how: { grid: boolean; held?: WireAppState; healAt?: number }): Promise<{ canvas: FakeCanvas; sock: FakeSceneSocket; answer(): Promise<void> }> {
    const route = filesRoute(UNFLUSHED, true);
    const { session, canvas, sock } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    pick(canvas, RED);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: the stroke's push is on the wire and red waits behind it")
      .toEqual({ pushed: [undefined], queued: true });
    session.degrade();
    pick(canvas, WHITE);
    readTab(tab.id)!.content = DISK_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: DISK_TEXT }]);
    turnReadOnlyAndBack(tab, session);
    sock.frame(sceneSnapshot([], { path: A, appState: how.held ?? WHITE, version: how.healAt ?? 6 }));
    expect(canvas.snapshots.at(-1)?.appState, "fixture: the snapshot hands the board red").toEqual({ ...(how.held ?? WHITE), ...RED });
    if (how.grid) pick(canvas, GRID);
    return {
      canvas,
      sock,
      async answer() {
        route.release();
        await vi.advanceTimersByTimeAsync(0);
        await saving;
        expect(readTab(tab.id)!.saved, "fixture: the write is taken").toBe(DISK_TEXT);
      },
    };
  }

  /// The write's own update at version 7: the stroke it changed, and no appState, since its text named the background the authority held.
  const ownUpdate = { type: "update", version: 7, elements: [sceneElement("stroke")] };

  test("the stroke's ack alone reaches the version of a no-op write and clears the retired red background", async () => {
    const tab = installBoard();
    const { canvas, sock, answer } = await whiteHeldOverQueuedRed(tab, { grid: false });
    const from = canvas.updates.length;
    await answer();
    expect(canvas.updates.slice(from)).toEqual([]);
    sock.frame({ type: "push-ok", changed: true, version: 7 });

    expect(canvas.updates.slice(from).map((u) => u.appState)).toEqual([WHITE]);
    expect(pushedOn(sock)).toEqual([undefined]);
  });

  test("the ack of green hands the board the grid picked while green was on the wire", async () => {
    const tab = installBoard();
    const { canvas, sock, answer } = await whiteHeldOverQueuedRed(tab, { grid: false });
    await answer();
    sock.frame({ type: "push-ok", changed: false, version: 6 });
    pick(canvas, GREEN);
    sock.frame(ownUpdate);
    pick(canvas, GRID);
    sock.frame({ type: "retry-push", replace: "7" });
    expect(pushedOn(sock)).toEqual([undefined, GREEN, GREEN]);
    const from = canvas.updates.length;
    sock.frame({ type: "push-ok", changed: true, version: 8 });

    expect(canvas.updates.slice(from).map((u) => u.appState)).toEqual([{ ...GREEN, ...GRID }]);
  });

  /// The stroke's push challenged and acked, the push that waited acked where `grid` (it sends the grid), and a clean flush; then a peer's stroke.
  function drainThenPeer(sock: FakeSceneSocket, grid: boolean): void {
    sock.frame({ type: "retry-push", replace: "7" });
    sock.frame({ type: "push-ok", changed: true, version: 8 });
    if (grid) sock.frame({ type: "push-ok", changed: true, version: 9 });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "11000" });
    sock.frame({ type: "update", version: grid ? 10 : 9, elements: [sceneElement("peer")] });
  }

  /// The appState of each update the board was handed from the `from`th on, what was pushed, and what the tab holds.
  const endFrom = (tab: FileTab, canvas: FakeCanvas, sock: FakeSceneSocket, from: number) => ({
    handed: canvas.updates.slice(from).map((u) => u.appState),
    sent: pushedOn(sock),
    redPushes: redPushes(),
    red: readTab(tab.id)!.content.includes(RED.viewBackgroundColor),
    savedRed: readTab(tab.id)!.saved.includes(RED.viewBackgroundColor),
    dirty: isDirty(readTab(tab.id)!),
  });

  test.each([
    ["", "", false, WHITE, [undefined, undefined]],
    [" and the grid picked", " with the grid", true, { ...WHITE, ...GRID }, [undefined, undefined, { ...WHITE, ...GRID }]],
  ] as const)("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, the authority's own white picked again on it and its Cmd+S of a text that names white sent and held; the tab turned read only and writable again and the authority's snapshot healing the session%s; the write taken by a session that cannot write the file, naming the version it holds, before its own update, which names no appState, then the pushes acked and flushed and a peer's stroke: the board is handed nothing until that update, white%s at it and no appState at the peer's stroke, no push carries red, and the tab reads saved with no red in its text or its saved text", async (_picked, _shown, grid, shown, sent) => {
    const tab = installBoard();
    const { canvas, sock, answer } = await whiteHeldOverQueuedRed(tab, { grid });
    const from = canvas.updates.length;
    await answer();
    const beforeUpdate = canvas.updates.slice(from).map((u) => u.appState);
    sock.frame(ownUpdate);
    drainThenPeer(sock, grid);

    expect({ beforeUpdate, ...endFrom(tab, canvas, sock, from) }).toEqual({
      beforeUpdate: [],
      handed: [shown, undefined],
      sent,
      redPushes: 0,
      red: false,
      savedRed: false,
      dirty: false,
    });
  });

  test.each([
    ["", "", false, WHITE, [undefined, undefined]],
    [" and the grid picked", " with the grid", true, { ...WHITE, ...GRID }, [undefined, undefined, { ...WHITE, ...GRID }]],
  ] as const)("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, the authority's own white picked again on it and its Cmd+S of a text that names white sent and held; the tab turned read only and writable again and the authority's snapshot healing the session%s; the write's own update, which names no appState, before the write is taken by a session that cannot write the file, naming the version it holds, then the pushes acked and flushed and a peer's stroke: the board is handed no appState at that update, white%s at the answer and no appState at the peer's stroke, no push carries red, and the tab reads saved with no red in its text or its saved text (control)", async (_picked, _shown, grid, shown, sent) => {
    const tab = installBoard();
    const { canvas, sock, answer } = await whiteHeldOverQueuedRed(tab, { grid });
    const from = canvas.updates.length;
    sock.frame(ownUpdate);
    await answer();
    drainThenPeer(sock, grid);

    expect(endFrom(tab, canvas, sock, from)).toEqual({
      handed: [undefined, shown, undefined],
      sent,
      redPushes: 0,
      red: false,
      savedRed: false,
      dirty: false,
    });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, the authority's own white picked again on it and its Cmd+S of a text that names white sent and held; the tab turned read only and writable again and the authority's snapshot healing the session names a peer's green; the write taken by a session that cannot write the file, naming the version it holds, before a peer's stroke and the write's own update, which names white: the board is handed no appState at the peer's stroke and white at the write's update, and never green (control)", async () => {
    const tab = installBoard();
    const { canvas, sock, answer } = await whiteHeldOverQueuedRed(tab, { grid: false, held: GREEN, healAt: 5 });
    const from = canvas.updates.length;
    await answer();
    sock.frame({ type: "update", version: 6, elements: [sceneElement("peer")] });
    sock.frame({ type: "update", version: 7, elements: [sceneElement("stroke")], appState: WHITE });

    expect(canvas.updates.slice(from).map((u) => u.appState)).toEqual([undefined, WHITE]);
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, the authority's own white picked again on it and its Cmd+S of a text that names white sent and held; the tab turned read only and writable again and the authority's snapshot healing the session; the write taken by a session that cannot write the file, naming the version it holds, before another snapshot of the authority's below that version, as a resolution in any window sends one, and the write's own update, which names no appState: the board is handed white by that snapshot and no appState by the update (control)", async () => {
    const tab = installBoard();
    const { canvas, sock, answer } = await whiteHeldOverQueuedRed(tab, { grid: false, healAt: 5 });
    const snapshots = canvas.snapshots.length;
    const updates = canvas.updates.length;
    await answer();
    sock.frame(sceneSnapshot([], { path: A, appState: WHITE, version: 6 }));
    sock.frame(ownUpdate);

    expect({ snapshots: canvas.snapshots.slice(snapshots).map((s) => s.appState), updates: canvas.updates.slice(updates).map((u) => u.appState) })
      .toEqual({ snapshots: [WHITE], updates: [undefined] });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, the authority's own white picked again on it and its Cmd+S of a text that names white sent and held; the tab turned read only and writable again and the authority's snapshot healing the session; the write taken by a session that cannot write the file, naming the version it holds, before the stroke's push is acked as changing nothing; then green picked, whose push is on the wire as the write's own update, which names no appState, comes, and that push challenged by the write, sent again and acked: the board is handed no appState at that update, green at its ack and no appState at a peer's later stroke", async () => {
    const tab = installBoard();
    const { canvas, sock, answer } = await whiteHeldOverQueuedRed(tab, { grid: false });
    await answer();
    sock.frame({ type: "push-ok", changed: false, version: 6 });
    pick(canvas, GREEN);
    expect(pushedOn(sock).at(-1), "fixture: green's push is on the wire").toEqual(GREEN);
    const from = canvas.updates.length;
    sock.frame(ownUpdate);
    const atUpdate = canvas.updates.slice(from).map((u) => u.appState);
    const updated = canvas.updates.length;
    sock.frame({ type: "retry-push", replace: "7" });
    expect(pushedOn(sock), "fixture: green sent again").toEqual([undefined, GREEN, GREEN]);
    sock.frame({ type: "push-ok", changed: true, version: 8 });
    const atAck = canvas.updates.slice(updated).map((u) => u.appState);
    const acked = canvas.updates.length;
    sock.frame({ type: "update", version: 9, elements: [sceneElement("peer")] });

    expect({ atUpdate, atAck, atPeer: canvas.updates.slice(acked).map((u) => u.appState) }).toEqual({ atUpdate: [undefined], atAck: [GREEN], atPeer: [undefined] });
  });

  test.each([
    ["the grid picked before the write is taken, which waits behind the stroke's push", true],
    ["the grid picked once the stroke's push is acked", false],
  ] as const)("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, the authority's own white picked again on it and its Cmd+S of a text that names white sent and held; the tab turned read only and writable again and the authority's snapshot healing the session hands the board red; %s, and the write taken by a session that cannot write the file, naming the version it holds, and the stroke's push acked as changing nothing before the write's own update, which names no appState, so that a push of white with the grid is on the wire as that update comes; then that push challenged by the write, sent again, acked and flushed and a peer's stroke: the board is handed no appState at that update, white with the grid at the push's ack and no appState at the peer's stroke, and no push carries red", async (_grid, queued) => {
    const tab = installBoard();
    const { canvas, sock, answer } = await whiteHeldOverQueuedRed(tab, { grid: queued });
    const from = canvas.updates.length;
    await answer();
    sock.frame({ type: "push-ok", changed: false, version: 6 });
    if (!queued) pick(canvas, GRID);
    expect(pushedOn(sock), "fixture: the stroke's push, then white with the grid on the wire").toEqual([undefined, { ...WHITE, ...GRID }]);
    sock.frame(ownUpdate);
    const atUpdate = canvas.updates.slice(from).map((u) => u.appState);
    const updated = canvas.updates.length;
    sock.frame({ type: "retry-push", replace: "7" });
    expect(pushedOn(sock), "fixture: white with the grid sent again").toEqual([undefined, { ...WHITE, ...GRID }, { ...WHITE, ...GRID }]);
    sock.frame({ type: "push-ok", changed: true, version: 8 });
    const atAck = canvas.updates.slice(updated).map((u) => u.appState);
    const acked = canvas.updates.length;
    sock.frame({ type: "flush", dirty: false, mtime_ns: "11000" });
    sock.frame({ type: "update", version: 9, elements: [sceneElement("peer")] });

    expect({ atUpdate, atAck, atPeer: canvas.updates.slice(acked).map((u) => u.appState), redPushes: redPushes() }).toEqual({
      atUpdate: [undefined],
      atAck: [{ ...WHITE, ...GRID }],
      atPeer: [undefined],
      redPushes: 0,
    });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, the authority's own white picked again on it and its Cmd+S of a text that names white sent and held; the tab turned read only and writable again and the authority's snapshot healing the session; the write taken by a session that cannot write the file, naming the version it holds, then Reload from disk taking the disk's green scene through the session before the write's own update, which names no appState: the board is handed no appState by that update (control)", async () => {
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({ ...TOOK_DISK, content: drawing(GREEN), authority_version: 8 });
    const tab = installBoard();
    const { canvas, sock, answer } = await whiteHeldOverQueuedRed(tab, { grid: false });
    await answer();
    await reloadFromDisk(tab);
    const from = canvas.updates.length;
    sock.frame(ownUpdate);

    expect({ resolved: resolve.mock.calls.map((c) => c[1]), handed: canvas.updates.slice(from).map((u) => u.appState) })
      .toEqual({ resolved: ["reload"], handed: [undefined] });
  });

  test.each([
    ["before its own update, which names no appState: the board is handed nothing at the answer and white at that update", true, [], [WHITE]],
    ["after its own update, which names no appState: the board is handed no appState at that update and white at the answer", false, [WHITE], [undefined]],
  ] as const)("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, the authority's own white picked again on it and its Cmd+S of a text that names white sent and held; the tab turned read only and writable again, which hands the board red, and no snapshot of the authority's heals the session; the write taken by a session that cannot write the file, naming the version it holds, %s; the stroke's push challenged, acked and flushed then hands it nothing, and no push carries red", async (_order, late, answerHands, updateHands) => {
    const route = filesRoute(UNFLUSHED, true);
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    pick(canvas, RED);
    session.degrade();
    pick(canvas, WHITE);
    readTab(tab.id)!.content = DISK_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: DISK_TEXT }]);
    // What the board is handed while `step` runs.
    const handedBy = async (step: () => unknown) => {
      const from = canvas.updates.length;
      await step();
      return canvas.updates.slice(from).map((u) => u.appState);
    };
    expect(await handedBy(() => turnReadOnlyAndBack(tab, session)), "fixture: the turn hands the board red").toEqual([RED]);
    const answer = () => handedBy(async () => {
      route.release();
      await vi.advanceTimersByTimeAsync(0);
      await saving;
    });
    const update = () => handedBy(() => sock.frame(ownUpdate));
    let atAnswer: (WireAppState | undefined)[];
    let atUpdate: (WireAppState | undefined)[];
    if (late) {
      atAnswer = await answer();
      atUpdate = await update();
    } else {
      atUpdate = await update();
      atAnswer = await answer();
    }
    const drained = await handedBy(() => {
      sock.frame({ type: "retry-push", replace: "7" });
      sock.frame({ type: "push-ok", changed: true, version: 8 });
      sock.frame({ type: "flush", dirty: false, mtime_ns: "11000" });
    });

    expect({ atAnswer, atUpdate, drained, redPushes: redPushes() }).toEqual({ atAnswer: answerHands, atUpdate: updateHands, drained: [], redPushes: 0 });
  });

  test("a stroke drawn and red picked on a live board whose authority holds a disk conflict, their push on the wire, then blue picked, which waits behind it; the session degraded, the authority's own white picked again on it and its Cmd+S of a text that names white sent and held; the tab turned read only and writable again, which hands the board blue, and Reload from disk sent and held out; the write's own update, which names no appState, then red's push acked, so that blue still waits for the Reload, and another snapshot of the authority's naming red, as a resolution in any window sends one, which hands the board blue: the write taken by a session that cannot write the file, naming the version it holds, hands the board red, and no push carries blue (control)", async () => {
    let failReload: () => void = () => {};
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => new Promise((_, reject) => {
      failReload = () => reject(new ApiError(500, "disk on fire"));
    }));
    const route = filesRoute(UNFLUSHED, true);
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE, conflicted: true }));
    canvas.pending = [sceneElement("stroke")];
    pick(canvas, RED);
    pick(canvas, BLUE);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: red's push is on the wire and blue waits behind it")
      .toEqual({ pushed: [RED], queued: true });
    session.degrade();
    pick(canvas, WHITE);
    readTab(tab.id)!.content = DISK_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: DISK_TEXT }]);
    const turned = canvas.updates.length;
    turnReadOnlyAndBack(tab, session);
    expect(canvas.updates.slice(turned).map((u) => u.appState), "fixture: the turn hands the board blue").toEqual([BLUE]);
    const reloading = forceReloadFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    expect(confirmState.open, "fixture: Reload from disk asks first").toBe(true);
    resolveConfirm(true);
    await vi.advanceTimersByTimeAsync(0);
    expect(resolve.mock.calls.length, "fixture: the Reload's resolution is out").toBe(1);
    sock.frame(ownUpdate);
    sock.frame({ type: "push-ok", changed: true, version: 8 });
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: blue still waits behind the acked push")
      .toEqual({ pushed: [RED], queued: true });
    sock.frame(sceneSnapshot([sceneElement("stroke")], { path: A, appState: RED, version: 8 }));
    expect(canvas.snapshots.at(-1)?.appState, "fixture: the snapshot hands the board blue").toEqual(BLUE);
    const from = canvas.updates.length;
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    expect(readTab(tab.id)!.saved, "fixture: the write is taken").toBe(DISK_TEXT);
    const handed = canvas.updates.slice(from).map((u) => u.appState);
    failReload();
    await reloading.catch(() => {});
    await vi.advanceTimersByTimeAsync(0);

    expect({ handed, sent: pushedOn(sock) }).toEqual({ handed: [RED], sent: [RED] });
  });
});

describe("a pick that waited behind a stroke as the tab turned read only and writable again, once the board's socket is lost or a move on its way is heard", () => {
  /// The tab turned read only and writable again, as its host reports it.
  function turnReadOnlyAndBack(tab: FileTab, session: SceneSession): void {
    applyFsWritable(tab.id, false);
    session.tabTurnedReadOnly();
    applyFsWritable(tab.id, true);
  }

  /// A stroke's push on the wire of a live board, red picked to wait behind it, then the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held by a files route that answers it as taken by a session that cannot write the file, naming version 7; then the tab turned read only and writable again and the authority's snapshot at version 6 healing the session. The board, its session, socket and id, and the write's answer let in, which ends the save.
  async function healedWithWriteHeld(tab: FileTab): Promise<{ session: SceneSession; canvas: FakeCanvas; sock: FakeSceneSocket; client: string | null; answer(): Promise<void> }> {
    const route = filesRoute(UNFLUSHED, true);
    const { session, canvas, sock, client } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    pick(canvas, RED);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: the stroke's push is on the wire and red waits behind it")
      .toEqual({ pushed: [undefined], queued: true });
    session.degrade();
    pick(canvas, BLUE);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    turnReadOnlyAndBack(tab, session);
    sock.frame(sceneSnapshot([], { path: A, appState: WHITE, version: 6 }));
    return {
      session,
      canvas,
      sock,
      client,
      async answer() {
        route.release();
        await vi.advanceTimersByTimeAsync(0);
        await saving;
        expect(readTab(tab.id)!.saved, "fixture: the write is taken").toBe(BLUE_TEXT);
      },
    };
  }

  /// The authority's update naming blue at version 7.
  const blueUpdate = { type: "update", version: 7, elements: [], appState: BLUE };

  /// `healedWithWriteHeld`, then the grid picked, which waits behind the stroke's push, and the tab turned read only and writable again once more, which leaves the grid in the push that waited alone; then `later` picked where one is named, and the authority's update naming blue.
  async function gridLeftInQueue(tab: FileTab, later?: WireAppState): ReturnType<typeof healedWithWriteHeld> {
    const board = await healedWithWriteHeld(tab);
    pick(board.canvas, GRID);
    turnReadOnlyAndBack(tab, board.session);
    expect({ claim: board.session.closeReading().appStateClaim, queued: board.session.closeReading().queued }, "fixture: the grid waits behind the stroke's push and the session's claim has ended")
      .toEqual({ claim: false, queued: true });
    if (later !== undefined) pick(board.canvas, later);
    board.sock.frame(blueUpdate);
    return board;
  }

  /// `sock` opened and greeted, its first snapshot echoed with blue at version 7.
  function echoesBlue(sock: FakeSceneSocket): FakeSceneSocket {
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: BLUE, version: 7 }));
    return sock;
  }

  /// A move on its way heard on the board's socket `sock`: the board's lookup at the old path, checked and greeted.
  function lookupOfMove(sock: FakeSceneSocket, client: string | null): FakeSceneSocket {
    sock.frame(moved(A, B, client, intent(2), false));
    return greetedFollowDial(lastSceneSocket() === sock ? nextDial() : lastSceneSocket(), A, client);
  }

  test.each([
    ["the socket lost", "the next socket's snapshot", "lost", A],
    ["a move on its way heard and the board's lookup echoed at the old path", "that snapshot", "abort", A],
    ["a move on its way heard, the board's lookup answered at Done and the destination's probe echoed", "the probe's snapshot", "done", B],
  ] as const)("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the tab turned read only and writable again, the authority's snapshot healing the session and the grid picked, then the tab turned read only and writable again once more; the authority's update names blue and the write is taken by a session that cannot write the file, naming the version it holds, then %s before the stroke's push is acked: %s has the session offer blue with the grid, and no push carries red", async (_then, _snapshot, how, path) => {
    const tab = installBoard();
    const { sock, client, answer } = await gridLeftInQueue(tab);
    await answer();
    let next: FakeSceneSocket;
    if (how === "lost") {
      sock.closeFromServer(1006);
      next = echoesBlue(nextDial());
    } else {
      const lookup = lookupOfMove(sock, client);
      if (how === "abort") {
        next = echoesBlue(lookup);
      } else {
        lookup.frame(moved(A, B, client, intent(2), true));
        next = greetedFollowDial(nextDial(), B, client);
        next.frame(echoedSnapshot(next, [], { appState: BLUE, version: 7 }));
      }
    }

    expect({ offered: pushedOn(next), redPushes: redPushes(), path: readTab(tab.id)?.path }).toEqual({ offered: [{ ...BLUE, ...GRID }], redPushes: 0, path });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the tab turned read only and writable again, the authority's snapshot healing the session and the grid picked, then the tab turned read only and writable again once more; the authority's update names blue and the stroke's push acked, which sends the push that waited, then the socket lost before that push is acked and the write taken by a session that cannot write the file, naming the version it holds: the next socket's snapshot has the session offer blue with the grid", async () => {
    const tab = installBoard();
    const { sock, answer } = await gridLeftInQueue(tab);
    sock.frame({ type: "push-ok", changed: true, version: 8 });
    expect(pushedOn(sock).length, "fixture: the push that waited is on the wire").toBe(2);
    sock.closeFromServer(1006);
    const next = nextDial();
    await answer();
    echoesBlue(next);

    expect(pushedOn(next)).toEqual([{ ...BLUE, ...GRID }]);
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the tab turned read only and writable again, the authority's snapshot healing the session and the grid picked, then the tab turned read only and writable again once more; the authority's update names blue, then the socket lost before the write is taken by a session that cannot write the file, naming the version it holds: no push carries red (control)", async () => {
    const tab = installBoard();
    const { sock, answer } = await gridLeftInQueue(tab);
    sock.closeFromServer(1006);
    const next = nextDial();
    await answer();
    echoesBlue(next);

    expect(redPushes()).toBe(0);
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the tab turned read only and writable again, the authority's snapshot healing the session and the grid picked, then the tab turned read only and left so; the authority's update names blue and the write is taken by a session that cannot write the file, naming the version it holds, then the socket lost: the next socket's snapshot hands the board blue without the grid, and the session offers nothing and holds no claim (control)", async () => {
    const tab = installBoard();
    const { session, canvas, sock, answer } = await healedWithWriteHeld(tab);
    pick(canvas, GRID);
    applyFsWritable(tab.id, false);
    session.tabTurnedReadOnly();
    sock.frame(blueUpdate);
    await answer();
    sock.closeFromServer(1006);
    const next = echoesBlue(nextDial());

    expect({ handed: canvas.snapshots.at(-1)?.appState, offered: pushedOn(next), claim: session.closeReading().appStateClaim }).toEqual({ handed: BLUE, offered: [], claim: false });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the tab turned read only and writable again, the authority's snapshot healing the session, the tab turned read only and writable again once more and the grid picked; the authority's update names blue and the write is taken by a session that cannot write the file, naming the version it holds, then the socket lost: the next socket's snapshot has the session offer blue with the grid, and no push carries red (control)", async () => {
    const tab = installBoard();
    const { session, canvas, sock, answer } = await healedWithWriteHeld(tab);
    turnReadOnlyAndBack(tab, session);
    pick(canvas, GRID);
    sock.frame(blueUpdate);
    await answer();
    sock.closeFromServer(1006);
    const next = echoesBlue(nextDial());

    expect({ offered: pushedOn(next), redPushes: redPushes() }).toEqual({ offered: [{ ...BLUE, ...GRID }], redPushes: 0 });
  });

  test.each([
    ["green", "green with the grid", GREEN, { ...GREEN, ...GRID }],
    ["a grid size", "blue with the grid and its size", { gridSize: 40 }, { ...BLUE, ...GRID, gridSize: 40 }],
  ] as const)("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the tab turned read only and writable again, the authority's snapshot healing the session and the grid picked, then the tab turned read only and writable again once more and %s picked; the authority's update names blue and the write is taken by a session that cannot write the file, naming the version it holds, then a move on its way heard and the board's lookup echoed at the old path: that snapshot has the session offer %s, and no push carries red (control)", async (_later, _offered, later, offered) => {
    const tab = installBoard();
    const { sock, client, answer } = await gridLeftInQueue(tab, later);
    await answer();
    const next = echoesBlue(lookupOfMove(sock, client));

    expect({ offered: pushedOn(next), redPushes: redPushes() }).toEqual({ offered: [offered], redPushes: 0 });
  });

  test("a stroke's push on the wire of a live board, then the grid picked, which waits behind it; the server closes the session for good: the session holds no claim (control)", () => {
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    pick(canvas, GRID);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: the stroke's push is on the wire and the grid waits behind it")
      .toEqual({ pushed: [undefined], queued: true });
    sock.frame({ type: "closed", reason: "reset" });

    expect(session.closeReading().appStateClaim).toBe(false);
  });

  test("red picked on a live board whose authority holds a disk conflict, its push on the wire with no answer, then Reload from disk takes the disk's scene through the board's session, and the socket lost: the next socket's snapshot has the session offer nothing, and no push but the first carries red (control)", async () => {
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(TOOK_DISK);
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE, conflicted: true }));
    pick(canvas, RED);
    expect(pushedOn(sock), "fixture: red goes out").toEqual([{ ...WHITE, ...RED }]);
    await reloadFromDisk(tab);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: WHITE }));

    expect({ offered: pushedOn(next), redPushes: redPushes() }).toEqual({ offered: [], redPushes: 1 });
  });
});

describe("a pick that waited behind another pick of the same key on the wire as the tab turned read only and writable again, once the board's socket is lost", () => {
  test("red picked on a live board and its push on the wire, then blue picked, which waits behind it; the tab turned read only and writable again, which ends the session's claim, then the socket lost: the next socket's snapshot has the board handed blue and the session offer blue, the later pick, and no push but the first carries red (control)", () => {
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    pick(canvas, RED);
    pick(canvas, BLUE);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: red's push is on the wire and blue waits behind it")
      .toEqual({ pushed: [RED], queued: true });
    applyFsWritable(tab.id, false);
    session.tabTurnedReadOnly();
    applyFsWritable(tab.id, true);
    expect(session.closeReading().appStateClaim, "fixture: the session's claim has ended").toBe(false);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: WHITE }));

    expect({ handed: canvas.snapshots.at(-1)?.appState, offered: pushedOn(next), redPushes: redPushes() })
      .toEqual({ handed: BLUE, offered: [BLUE], redPushes: 1 });
  });
});

describe("a pick that waited behind a stroke and was picked again on the degraded board, once a write of the text that names the later pick is answered before the push that waited is acked", () => {
  /// A stroke's push on the wire of a live board, red picked to wait behind it, then the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held by a files route that answers it as taken by a session that cannot write the file, naming version 7; then the stroke's push acked, which sends the push that waited, with red. The board, its session and socket, and the write's answer let in, which ends the save.
  async function redSentAfterBlueWent(tab: FileTab): Promise<{ session: SceneSession; canvas: FakeCanvas; sock: FakeSceneSocket; answer(): Promise<void> }> {
    const route = filesRoute(UNFLUSHED, true);
    const { session, canvas, sock } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    pick(canvas, RED);
    expect({ pushed: pushedOn(sock), queued: session.closeReading().queued }, "fixture: the stroke's push is on the wire and red waits behind it")
      .toEqual({ pushed: [undefined], queued: true });
    session.degrade();
    pick(canvas, BLUE);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    sock.frame({ type: "push-ok", changed: true, version: 2 });
    expect(pushedOn(sock), "fixture: the stroke's ack sends the push that waited, with red").toEqual([undefined, { ...WHITE, ...RED }]);
    return {
      session,
      canvas,
      sock,
      async answer() {
        sock.frame({ type: "update", version: 7, elements: [], appState: BLUE });
        route.release();
        await vi.advanceTimersByTimeAsync(0);
        await saving;
        expect(readTab(tab.id)!.saved, "fixture: the write is taken").toBe(BLUE_TEXT);
      },
    };
  }

  /// `sock` opened and greeted, its first snapshot echoed with blue at version 7.
  function echoesBlue(sock: FakeSceneSocket): FakeSceneSocket {
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: BLUE, version: 7 }));
    return sock;
  }

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the stroke's push acked, which sends the push that waited, with red; the authority's update names blue and the write is taken by a session that cannot write the file, naming the version it holds, then the socket lost before that push is acked: the next socket's snapshot, which names blue, hands the board blue and has the session offer nothing", async () => {
    const tab = installBoard();
    const { canvas, sock, answer } = await redSentAfterBlueWent(tab);
    await answer();
    sock.closeFromServer(1006);
    const next = echoesBlue(nextDial());

    expect({ handed: canvas.snapshots.at(-1)?.appState, offered: pushedOn(next) }).toEqual({ handed: BLUE, offered: [] });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the stroke's push acked, which sends the push that waited, with red, then the tab turned read only and writable again; the authority's update names blue and the write is taken by a session that cannot write the file, naming the version it holds, then the socket lost before that push is acked: the next socket's snapshot, which names blue, hands the board blue and has the session offer nothing", async () => {
    const tab = installBoard();
    const { session, canvas, sock, answer } = await redSentAfterBlueWent(tab);
    applyFsWritable(tab.id, false);
    session.tabTurnedReadOnly();
    applyFsWritable(tab.id, true);
    await answer();
    sock.closeFromServer(1006);
    const next = echoesBlue(nextDial());

    expect({ handed: canvas.snapshots.at(-1)?.appState, offered: pushedOn(next) }).toEqual({ handed: BLUE, offered: [] });
  });

  test("a stroke's push on the wire of a live board, then red picked, which waits behind it; the session degraded, blue picked on it and its Cmd+S of a text that names blue sent and held; the stroke's push acked, which sends the push that waited, with red; the authority's update names blue and the write is taken by a session that cannot write the file, naming the version it holds, then the board leaves for Source and that push's ack and flush come on the socket kept for Source: back on the canvas past 300 ms over a peer's green, the board is handed green and nothing is offered", async () => {
    const tab = installBoard();
    const { sock, answer } = await redSentAfterBlueWent(tab);
    await answer();
    toSource(tab);
    sock.frame({ type: "push-ok", changed: true, version: 8 });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "4000000000" });
    await vi.advanceTimersByTimeAsync(300);
    const { canvas, sock: back } = backOnCanvas(tab, GREEN);

    expect({ handed: canvas.snapshots.at(-1)?.appState, offered: pushedOn(back) }).toEqual({ handed: GREEN, offered: [] });
  });
});

describe("a degraded board's admitted classic write answered after the board stopped", () => {
  /// A failure of the files route that says nothing of the file.
  const FAILED: WriteAnswer = { status: 500, body: { error: "disk on fire" } };

  /// Red picked on a degraded board whose text names blue, its Cmd+S sent and held as `answer` will answer it; its socket lost, and the next one refused as `reason` before the answer: the Cmd+S, the stop's save line and the held write.
  async function stoppedWhileWriting(tab: FileTab, answer: WriteAnswer, reason: string) {
    const route = filesRoute(answer, true);
    const { session, canvas, sock } = liveBoard(tab);
    session.degrade();
    pick(canvas, RED);
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame({ type: "error", reason, message: reason });
    const line = readTab(tab.id)?.saveError;
    expect({ line: line != null, unsaved: markedUnsaved(tab) }, "fixture: the board stopped").toEqual({ line: true, unsaved: true });
    return { saving, line, route };
  }

  test.each([
    ["unable to verify the board", "move-unverified"],
    ["its id in use", "client-id-in-use"],
  ] as const)("the next socket refused as %s, then the write lands: the tab takes the written text and file time, and keeps the stop's line and its unsaved mark", async (_case, reason) => {
    const tab = installBoard();
    const { saving, line, route } = await stoppedWhileWriting(tab, WRITTEN, reason);
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;

    expect({ saved: readTab(tab.id)?.saved, token: readTab(tab.id)?.savedMtimeNs, line: readTab(tab.id)?.saveError, unsaved: markedUnsaved(tab) })
      .toEqual({ saved: BLUE_TEXT, token: "2000000000", line, unsaved: true });
  });

  test.each([
    ["unable to verify the board", "move-unverified"],
    ["its id in use", "client-id-in-use"],
  ] as const)("the next socket refused as %s, then the write fails: the save line keeps the stop's line, and the tab still reads unsaved", async (_case, reason) => {
    const tab = installBoard();
    const { saving, line, route } = await stoppedWhileWriting(tab, FAILED, reason);
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;

    expect({ line: readTab(tab.id)?.saveError, unsaved: markedUnsaved(tab) }).toEqual({ line, unsaved: true });
  });
});

describe("the save line of a board stopped for its life while a push of its is in doubt", () => {
  /// A live board, red picked on it where `picked` and a Save of the tab sent where `saving`, then its socket lost and the next one refused as unable to verify the board: the Save and the stop's save line.
  async function stoppedAsUnverified(tab: FileTab, picked: boolean, saving: boolean) {
    const { canvas, sock } = liveBoard(tab);
    if (picked) pick(canvas, RED);
    const save = saving ? saveTabByPerson(readTab(tab.id)!) : Promise.resolve();
    await vi.advanceTimersByTimeAsync(0);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame({ type: "error", reason: "move-unverified", message: "move-unverified" });
    const line = readTab(tab.id)?.saveError;
    expect(line, "fixture: the board stopped with a save line").toBeTruthy();
    return { save, line };
  }

  test.each([
    ["red's push lost with its socket, the next socket refused as unable to verify the board, then the board leaves for Source", false],
    ["red's push lost with its socket as a Save of the tab waits on the board, the next socket refused as unable to verify the board", true],
  ] as const)("%s: the save line keeps the stop's line, and the tab reads unsaved", async (_case, saving) => {
    const tab = installBoard();
    const { save, line } = await stoppedAsUnverified(tab, true, saving);
    if (!saving) toSource(tab);
    await vi.advanceTimersByTimeAsync(10_000);
    await save;

    expect({ line: readTab(tab.id)?.saveError, unsaved: markedUnsaved(tab) }).toEqual({ line, unsaved: true });
  });

  test("nothing pushed, its socket lost and the next one refused as unable to verify the board, then the board leaves for Source: the save line keeps the stop's line, and the tab reads unsaved (control)", async () => {
    const tab = installBoard();
    const { line } = await stoppedAsUnverified(tab, false, false);
    toSource(tab);
    await vi.advanceTimersByTimeAsync(10_000);

    expect({ line: readTab(tab.id)?.saveError, unsaved: markedUnsaved(tab) }).toEqual({ line, unsaved: true });
  });
});

describe("a Save that waits on a board's flush as the board's canvas unbinds", () => {
  /// A live board, red picked on it and that push acked as changing the scene and not yet written; its socket lost and the next one dialed, opened and greeted; a Save of the tab sent, waiting on the board's flush; then, where `unbind`, the canvas unbound and, where `letGo`, the session let go with the release's linger: the files route, the Save and the next socket.
  async function saveWaitingOnFlush(tab: FileTab, unbind: boolean, letGo: boolean) {
    const route = filesRoute(WRITTEN);
    const { session, canvas, sock } = liveBoard(tab);
    pick(canvas, RED);
    sock.frame({ type: "push-ok", changed: true, version: 2 });
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    const save = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    if (unbind) session.unbindCanvas(canvas);
    if (letGo) releaseSceneSession(tab.id);
    return { route, save, next };
  }

  test.each([
    ["the canvas unbound and its session let go with the release's linger", true, true],
    ["the canvas unbound and its session kept", true, false],
    ["the canvas still bound (control)", false, false],
  ] as const)("%s, then the next socket refused as unable to verify the board: the save line keeps the stop's line on the next turn and long after, the tab reads unsaved, and nothing is written", async (_case, unbind, letGo) => {
    const tab = installBoard();
    const { route, save, next } = await saveWaitingOnFlush(tab, unbind, letGo);
    next.frame({ type: "error", reason: "move-unverified", message: "move-unverified" });
    const line = readTab(tab.id)?.saveError;
    expect(line, "fixture: the board stopped with the stop's line").toBe(BOARD_STOPPED_REASON);
    await vi.advanceTimersByTimeAsync(0);
    const onNextTurn = readTab(tab.id)?.saveError;
    await vi.advanceTimersByTimeAsync(5_000);
    await save;

    expect({ onNextTurn, later: readTab(tab.id)?.saveError, unsaved: markedUnsaved(tab), puts: route.puts })
      .toEqual({ onNextTurn: line, later: line, unsaved: true, puts: [] });
  });

  test("the canvas unbound and its session kept, and the board's flush not answered within its bound: the save line says why nothing is written, not in the stop's words, and nothing is written (control)", async () => {
    const tab = installBoard();
    const { route, save } = await saveWaitingOnFlush(tab, true, false);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 1_000);
    await save;
    const line = readTab(tab.id)?.saveError ?? null;

    expect({ line: line !== null, stopLine: line === BOARD_STOPPED_REASON, puts: route.puts }).toEqual({ line: true, stopLine: false, puts: [] });
  });

  test("the canvas unbound and its session kept, then a move of the file this page asked for answered with a durable item, so that the board looks its file up where it is, and the board's flush not answered within its bound: the save line is the follow's, as a Save of the following board gives, and nothing is written", async () => {
    const tab = installBoard();
    const moves: ((answer: MoveResponse) => void)[] = [];
    vi.spyOn(api, "list").mockResolvedValue([]);
    vi.spyOn(api, "putSession").mockResolvedValue(undefined);
    vi.spyOn(api, "move").mockImplementation(() => new Promise((resolve) => { moves.push(resolve); }));
    const { route, save, next } = await saveWaitingOnFlush(tab, true, false);
    let ended = false;
    void save.then(() => { ended = true; });
    const moving = fileOps.moveTo(A, B);
    await vi.advanceTimersByTimeAsync(0);
    expect(moves.length, "fixture: the move is sent").toBe(1);
    moves[0]({ renamed: [[A, B]], rewritten: [], conflicts: [], items: [{ from: { root: "workspace", path: A }, to: { root: "workspace", path: B }, intent_id: intent(1) }] } as MoveResponse);
    await moving;
    greetedFollowDial(nextDial(), A, dialOf(next).client);
    expect(ended, "fixture: the save still waits on the board's flush").toBe(false);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS);
    await save;
    const waited = readTab(tab.id)?.saveError;
    await cmdS(tab);

    expect({ waited, fresh: readTab(tab.id)?.saveError, puts: route.puts }).toEqual({ waited: BOARD_FOLLOW_REASON, fresh: BOARD_FOLLOW_REASON, puts: [] });
  });
});

describe("a board's background pick acked after the board left for Source", () => {
  /// A live board whose person picks `first`, which goes out in a push the buffer mirrors, then `then` while that push is out where it names one: the board's socket.
  function pickedWhileOut(tab: FileTab, first: WireAppState, then?: WireAppState): FakeSceneSocket {
    const { canvas, sock } = liveBoard(tab);
    pick(canvas, first);
    expect(sock.frames("push").map((f) => f.appState), "fixture: the pick goes out").toEqual([{ ...WHITE, ...first }]);
    if (then !== undefined) pick(canvas, then);
    readTab(tab.id)!.content = drawing({ ...WHITE, ...first, ...then });
    return sock;
  }

  /// The push's ack, then the flush that writes it, on `sock`.
  function ackedAndFlushed(sock: FakeSceneSocket): void {
    sock.frame({ type: "push-ok", changed: true, version: 2 });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "4000000000" });
  }

  test("a pick acked and flushed on the socket kept for Source, back on the canvas past 300 ms over a peer's newer background, is not pushed again and the board is handed the peer's", async () => {
    const tab = installBoard();
    const sock = pickedWhileOut(tab, RED);
    toSource(tab);
    ackedAndFlushed(sock);
    await vi.advanceTimersByTimeAsync(300);
    const { canvas } = backOnCanvas(tab, GREEN);

    expect(endOf(canvas)).toEqual({ redPushes: 1, handed: GREEN });
  });

  test("a pick acked and flushed before the board left for Source, back on the canvas past 300 ms over a peer's newer background, is not pushed again and the board is handed the peer's (control)", async () => {
    const tab = installBoard();
    const sock = pickedWhileOut(tab, RED);
    ackedAndFlushed(sock);
    toSource(tab);
    await vi.advanceTimersByTimeAsync(300);
    const { canvas } = backOnCanvas(tab, GREEN);

    expect(endOf(canvas)).toEqual({ redPushes: 1, handed: GREEN });
  });

  test("a second key picked while the push was out stays claimed after the ack on the socket kept for Source, and back on the canvas past 300 ms it is offered over the peer's background without the acked pick", async () => {
    const tab = installBoard();
    const sock = pickedWhileOut(tab, RED, GRID);
    toSource(tab);
    ackedAndFlushed(sock);
    await vi.advanceTimersByTimeAsync(300);
    const { sock: back } = backOnCanvas(tab, GREEN);

    expect({ pushed: pushedOn(back), redPushes: redPushes() }).toEqual({ pushed: [{ ...GREEN, ...GRID }], redPushes: 1 });
  });

  test("the same key picked again while the push was out stays claimed after the ack on the socket kept for Source, and back on the canvas past 300 ms it is offered once over the peer's background (control)", async () => {
    const tab = installBoard();
    const sock = pickedWhileOut(tab, RED, BLUE);
    toSource(tab);
    ackedAndFlushed(sock);
    await vi.advanceTimersByTimeAsync(300);
    const { sock: back } = backOnCanvas(tab, GREEN);

    expect({ pushed: pushedOn(back), redPushes: redPushes() }).toEqual({ pushed: [{ ...GREEN, ...BLUE }], redPushes: 1 });
  });

  test("red picked with its push on the wire, blue picked to wait behind it, then the session degraded and green picked; red's ack sends the push that waited, with blue, the board leaves for Source, and that push's ack and flush come on the socket kept for Source: back on the canvas past 300 ms green is offered over the authority's white (control)", async () => {
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    pick(canvas, RED);
    pick(canvas, BLUE);
    session.degrade();
    pick(canvas, GREEN);
    sock.frame({ type: "push-ok", changed: true, version: 2 });
    expect(pushedOn(sock), "fixture: red's ack sends the push that waited, with blue").toEqual([{ ...WHITE, ...RED }, { ...WHITE, ...BLUE }]);
    toSource(tab);
    ackedAndFlushed(sock);
    await vi.advanceTimersByTimeAsync(300);
    const { sock: back } = backOnCanvas(tab, WHITE);

    expect(pushedOn(back)).toEqual([{ ...WHITE, ...GREEN }]);
  });

  /// The new session's socket opened and greeted, and its first snapshot echoed with the authority's appState `held`.
  function snapshotOn(sock: FakeSceneSocket, held: WireAppState): void {
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: held }));
  }

  test("a pick whose push is out as the board leaves for Source, the board back on its canvas before that push's ack and flush come on the socket kept for Source, then the new session's first snapshot names a peer's newer background: the board is handed the peer's and the pick is not pushed again", async () => {
    const tab = installBoard();
    const sock = pickedWhileOut(tab, RED);
    toSource(tab);
    const { canvas, sock: back } = boardBack(tab);
    ackedAndFlushed(sock);
    snapshotOn(back, GREEN);

    expect({ pushed: pushedOn(back), ...endOf(canvas) }).toEqual({ pushed: [], redPushes: 1, handed: GREEN });
  });

  test("a pick whose push is out as the board leaves for Source, the board back on its canvas and the same key picked again there before that push's ack and flush come on the socket kept for Source: the new session's first snapshot has it offer the later pick over the peer's newer background (control)", async () => {
    const tab = installBoard();
    const sock = pickedWhileOut(tab, RED);
    toSource(tab);
    const { canvas, sock: back } = boardBack(tab);
    pick(canvas, BLUE);
    ackedAndFlushed(sock);
    snapshotOn(back, GREEN);

    expect({ pushed: pushedOn(back), redPushes: redPushes() }).toEqual({ pushed: [{ ...GREEN, ...BLUE }], redPushes: 1 });
  });

  /// Red picked with its push out as the board leaves for Source, the board back on its canvas, and a Reload from disk through the new session sent and held out, so that session offers nothing; then the new session's first snapshot echoed with the authority's white from before red's push landed. The board, the socket kept for Source, the new session's socket, the count of updates the board was handed until then, and a call that fails the Reload.
  async function backWithOfferHeld(tab: FileTab): Promise<{ canvas: FakeCanvas; sock: FakeSceneSocket; back: FakeSceneSocket; updates: number; failReload(): Promise<void> }> {
    let fail: () => void = () => {};
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => new Promise((_, reject) => {
      fail = () => reject(new ApiError(500, "disk on fire"));
    }));
    const sock = pickedWhileOut(tab, RED);
    toSource(tab);
    const { canvas, sock: back } = boardBack(tab);
    const reloading = forceReloadFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    expect(confirmState.open, "fixture: Reload from disk asks first").toBe(true);
    resolveConfirm(true);
    await vi.advanceTimersByTimeAsync(0);
    expect(resolve.mock.calls.length, "fixture: the Reload's resolution is out").toBe(1);
    snapshotOn(back, WHITE);
    expect(canvas.snapshots.at(-1)?.appState, "fixture: the snapshot hands the board red over white").toEqual(RED);
    expect(pushedOn(back), "fixture: the new session offers nothing while the Reload is out").toEqual([]);
    const failReload = async () => {
      fail();
      await reloading.catch(() => {});
      await vi.advanceTimersByTimeAsync(0);
    };
    return { canvas, sock, back, updates: canvas.updates.length, failReload };
  }

  /// The update the new session's socket brings for red's push, at the version its ack names.
  const redUpdate = { type: "update", version: 2, elements: [], appState: { ...WHITE, ...RED } };

  test("a pick whose push is out as the board leaves for Source, the board back on its canvas with a Reload from disk out, so that the new session offers nothing, and its first snapshot naming the authority's white from before that push landed; the kept socket's ack and flush come before the new socket's update for that push: from the snapshot on the board is handed red, and never white (regression control)", async () => {
    const tab = installBoard();
    const { canvas, sock, back, updates, failReload } = await backWithOfferHeld(tab);
    ackedAndFlushed(sock);
    back.frame(redUpdate);
    const handed = canvas.updates.slice(updates).map((u) => u.appState);
    await failReload();

    expect(handed).toEqual([RED]);
  });

  test("a pick whose push is out as the board leaves for Source, the board back on its canvas with a Reload from disk out, so that the new session offers nothing, and its first snapshot naming the authority's white from before that push landed; the new socket's update for that push comes before the kept socket's ack and flush: the board is last handed red (control)", async () => {
    const tab = installBoard();
    const { canvas, sock, back, failReload } = await backWithOfferHeld(tab);
    back.frame(redUpdate);
    ackedAndFlushed(sock);
    const handed = canvas.updates.at(-1)?.appState;
    await failReload();

    expect(handed).toEqual(RED);
  });

  test("a pick whose push is out as the board leaves for Source, the board back on its canvas with a Reload from disk out, so that the new session offers nothing, and its first snapshot naming the authority's white from before that push landed; the new socket's update for that push, then a peer's newer background, both before the kept socket's ack and flush: the board is last handed the peer's background", async () => {
    const tab = installBoard();
    const { canvas, sock, back, failReload } = await backWithOfferHeld(tab);
    back.frame(redUpdate);
    back.frame({ type: "update", version: 3, elements: [], appState: GREEN });
    expect(canvas.updates.at(-1)?.appState, "fixture: the board shows red over the peer's background").toEqual(RED);
    ackedAndFlushed(sock);
    const handed = canvas.updates.at(-1)?.appState;
    await failReload();

    expect(handed).toEqual(GREEN);
  });

  test("a pick whose push is out as the board leaves for Source, the board back on its canvas with a Reload from disk out, so that the new session offers nothing, and its first snapshot naming the authority's white from before that push landed; the kept socket's ack and flush, then the new socket's update for a peer's red and the update for that push, which names no appState since the authority already held red: from the ack on the board is handed red and never white (control)", async () => {
    const tab = installBoard();
    const { canvas, sock, back, updates, failReload } = await backWithOfferHeld(tab);
    ackedAndFlushed(sock);
    back.frame({ type: "update", version: 1, elements: [], appState: RED });
    back.frame({ type: "update", version: 2, elements: [sceneElement("picked")] });
    const handed = canvas.updates.slice(updates).map((u) => u.appState).filter((appState) => appState !== undefined);
    await failReload();

    expect({ shown: handed.at(-1), other: handed.filter((appState) => appState.viewBackgroundColor !== RED.viewBackgroundColor) })
      .toEqual({ shown: RED, other: [] });
  });

  test("a pick whose push is out as the board leaves for Source, the board back on its canvas offering it again and the grid picked to wait behind that offer; a Reload from disk through the session still out as the session degrades and another key is picked; the kept socket's ack and flush, then the offer's ack, which holds the push that waited for the Reload's answer, and a peer's newer background: once the Reload fails, the push that waited carries the peer's background with the grid and nothing of the acked pick", async () => {
    let failReload: () => void = () => {};
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => new Promise((_, reject) => {
      failReload = () => reject(new ApiError(500, "disk on fire"));
    }));
    const tab = installBoard();
    const sock = pickedWhileOut(tab, RED);
    toSource(tab);
    const { canvas, sock: back } = boardBack(tab);
    snapshotOn(back, WHITE);
    expect(pushedOn(back), "fixture: the new session offers the pick again").toEqual([{ ...WHITE, ...RED }]);
    pick(canvas, GRID);
    const session = sceneSessionFor(tab.id)!;
    expect(session.closeReading().queued, "fixture: the grid waits behind the offer").toBe(true);
    const reloading = forceReloadFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    expect(confirmState.open, "fixture: Reload from disk asks first").toBe(true);
    resolveConfirm(true);
    await vi.advanceTimersByTimeAsync(0);
    expect(resolve.mock.calls.length, "fixture: the Reload's resolution is out").toBe(1);
    session.degrade();
    pick(canvas, { zenModeEnabled: true });
    ackedAndFlushed(sock);
    back.frame({ type: "push-ok", changed: true, version: 3 });
    expect(pushedOn(back).length, "fixture: the push that waited is held for the Reload's answer").toBe(1);
    back.frame({ type: "update", version: 4, elements: [], appState: GREEN });
    failReload();
    await reloading.catch(() => {});
    await vi.advanceTimersByTimeAsync(0);

    expect({ pushed: pushedOn(back), redPushes: redPushes() }).toEqual({ pushed: [{ ...WHITE, ...RED }, { ...GREEN, ...GRID }], redPushes: 2 });
  });

  test("a pick whose push is out as the board leaves for Source, the board back on its canvas offering it again and the same key picked again to wait behind that offer; a Reload from disk through the session still out as the session degrades and another key is picked; the kept socket's ack and flush, then the offer's ack, which holds the push that waited for the Reload's answer, and a peer's newer background: once the Reload fails, the push that waited carries the later pick over the peer's background (control)", async () => {
    let failReload: () => void = () => {};
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => new Promise((_, reject) => {
      failReload = () => reject(new ApiError(500, "disk on fire"));
    }));
    const tab = installBoard();
    const sock = pickedWhileOut(tab, RED);
    toSource(tab);
    const { canvas, sock: back } = boardBack(tab);
    snapshotOn(back, WHITE);
    expect(pushedOn(back), "fixture: the new session offers the pick again").toEqual([{ ...WHITE, ...RED }]);
    pick(canvas, BLUE);
    const session = sceneSessionFor(tab.id)!;
    expect(session.closeReading().queued, "fixture: the later pick waits behind the offer").toBe(true);
    const reloading = forceReloadFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    expect(confirmState.open, "fixture: Reload from disk asks first").toBe(true);
    resolveConfirm(true);
    await vi.advanceTimersByTimeAsync(0);
    expect(resolve.mock.calls.length, "fixture: the Reload's resolution is out").toBe(1);
    session.degrade();
    pick(canvas, { zenModeEnabled: true });
    ackedAndFlushed(sock);
    back.frame({ type: "push-ok", changed: true, version: 3 });
    expect(pushedOn(back).length, "fixture: the push that waited is held for the Reload's answer").toBe(1);
    back.frame({ type: "update", version: 4, elements: [], appState: GREEN });
    failReload();
    await reloading.catch(() => {});
    await vi.advanceTimersByTimeAsync(0);

    expect({ pushed: pushedOn(back), redPushes: redPushes() }).toEqual({ pushed: [{ ...WHITE, ...RED }, { ...GREEN, ...BLUE }], redPushes: 2 });
  });
});

describe("a board's first snapshot with no file time held as the board leaves for Source", () => {
  test.each([
    ["a stroke's push acked as changing the scene and not yet written, so that the socket stays for the write as the board leaves", "", true],
    ["nothing of the board's unwritten, so that the socket goes as the board leaves", " (control)", false],
  ] as const)("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal, with %s: past the no-file bound the Source tab keeps its version and file time and reads no session%s", async (_case, _control, unwritten) => {
    const tab = installBoard();
    const { canvas, sock } = liveBoard(tab);
    if (unwritten) {
      canvas.pending = [sceneElement("stroke")];
      canvas.flushPendingLocal();
      sock.frame({ type: "push-ok", changed: true, version: 2 });
    }
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [sceneElement("held")], { appState: WHITE, mtime_ns: null, version: 9 }));
    await vi.advanceTimersByTimeAsync(1_000);
    const shown = (t = readTab(tab.id)) => ({ version: t?.authorityVersion, mtimeNs: t?.savedMtimeNs, mtime: t?.savedMtime, state: t?.doc?.state ?? null });
    const before = { ...shown(), state: null };
    toSource(tab);
    expect(next.closedByClient, "fixture: the socket stays only for an unwritten push").toBe(!unwritten);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS);

    expect(shown()).toEqual(before);
  });

  test("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal, with a stroke's push acked as changing the scene and not yet written, so that the socket stays for the write as the board leaves; then a move on its way heard on that socket: the board's record looks the old path up with the same id and resume=1, and once that lookup finds the file there the text typed in Source is written there once", async () => {
    const { puts } = filesRoute(WRITTEN);
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    sock.frame({ type: "push-ok", changed: true, version: 2 });
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [sceneElement("held")], { appState: WHITE, mtime_ns: null, version: 9 }));
    await vi.advanceTimersByTimeAsync(1_000);
    toSource(tab);
    expect(next.closedByClient, "fixture: the socket stays for the unwritten push").toBe(false);
    next.frame(moved(A, B, client, intent(1), false));
    const lookup = greetedFollowDial(nextDial(), A, client);
    typeBlue(tab);
    await cmdS(tab);
    const heldOnLookup = puts.length;
    lookup.frame(echoedSnapshot(lookup, [], { appState: WHITE }));
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ heldOnLookup, puts }).toEqual({ heldOnLookup: 0, puts: [{ path: A, text: BLUE_TEXT }] });
  });
});

describe("a board's echoed first snapshot with no file time held for the removal as a resolution's snapshot comes on the same socket", () => {
  /// A live board with a move on its way heard on its socket, its session's lookup of the old path greeted and, where `inSource`, the board left for Source so that its record looks the old path up instead; that lookup's first snapshot echoed with a file time where `timed`, or with none, held for the removal; then a snapshot naming no id at the old path with a file time and an element of its own on that lookup, as a resolution in any window sends one to every socket of the file; then past the no-file bound: the board, the lookup and the tab.
  async function fannedOnLookup(inSource: boolean, timed: boolean) {
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    if (inSource) toSource(tab);
    const lookup = greetedFollowDial(nextDial(), A, client);
    lookup.frame(echoedSnapshot(lookup, [], { appState: WHITE, mtime_ns: timed ? "9000" : null }));
    lookup.frame(sceneSnapshot([sceneElement("fanned")], { path: A, appState: WHITE, mtime_ns: "11000", version: 3 }));
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 1_000);
    return { canvas, lookup, tab: readTab(tab.id)! };
  }

  test.each([
    ["with no file time", "", false],
    ["with a file time, so that the socket took it", " (control)", true],
  ] as const)("a move on its way heard on a live board's socket, and its session's lookup echoed at the old path %s, then a snapshot naming no id at that path with a file time: the board does not stop, so it is handed that snapshot on the open lookup and the tab shows no save line and does not read unsaved%s", async (_case, _control, timed) => {
    const { canvas, lookup, tab } = await fannedOnLookup(false, timed);

    expect({ handed: canvas.snapshots.at(-1)?.elements.map((el) => el.id), open: !lookup.closedByClient, state: tab.doc?.state, line: tab.saveError ?? null, unsaved: markedUnsaved(tab) })
      .toEqual({ handed: ["fanned"], open: true, state: "attached", line: null, unsaved: false });
  });

  test("a move on its way heard on a live board's socket and the board left for Source, its record's lookup echoed at the old path with no file time, then a snapshot naming no id at that path with a file time: the board does not stop, so the tab shows no save line and does not read unsaved, and a Cmd+S of the text typed in Source writes it there once", async () => {
    const { puts } = filesRoute(WRITTEN);
    const { tab } = await fannedOnLookup(true, false);
    const atFan = { line: tab.saveError ?? null, unsaved: markedUnsaved(tab) };
    typeBlue(tab);
    await cmdS(tab);

    expect({ atFan, puts }).toEqual({ atFan: { line: null, unsaved: false }, puts: [{ path: A, text: BLUE_TEXT }] });
  });
});

describe("a board's scene frames that come behind an echoed first snapshot with no file time held for the removal", () => {
  /// The tab's version and file time, as the layout holds it.
  const tokens = (tab: FileTab) => [readTab(tab.id)?.authorityVersion, readTab(tab.id)?.savedMtimeNs];

  /// What the tab and the board show: the tab's version and file time, how many snapshots and updates the board was handed, and the appState of each push sent on `lookup`.
  const shown = (tab: FileTab, canvas: FakeCanvas, lookup: FakeSceneSocket) =>
    ({ tokens: tokens(tab), snapshots: canvas.snapshots.length, updates: canvas.updates.length, pushed: pushedOn(lookup) });

  /// A live board with a move on its way heard on its socket and its session's lookup of the old path greeted, that lookup's first snapshot echoed at version 2 with no file time and held for the removal; then, unless `fan` is "none", a disk conflict and a snapshot naming no id at the old path at version 2, with no file time ("untimed") or with one ("timed"), as an unchanged resolution in any window sends one to every socket of the file: the tab, the board, the lookup, and what they showed before the lookup's first snapshot (`shown`).
  function heldOnLookup(fan: "none" | "untimed" | "timed") {
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    const lookup = greetedFollowDial(nextDial(), A, client);
    const before = shown(tab, canvas, lookup);
    lookup.frame(echoedSnapshot(lookup, [], { appState: WHITE, mtime_ns: null, version: 2 }));
    if (fan !== "none") {
      lookup.frame({ type: "conflict", active: true, disk_mtime_ns: null });
      lookup.frame(sceneSnapshot([], { path: A, appState: WHITE, mtime_ns: fan === "timed" ? "22000" : null, version: 2 }));
    }
    return { tab, canvas, lookup, before };
  }

  /// A peer's update on `sock` naming a new element and blue at version 3, then a clean flush naming a file time.
  function peerUpdateThenFlush(sock: FakeSceneSocket): void {
    sock.frame({ type: "update", version: 3, elements: [sceneElement("later")], appState: BLUE });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "123000" });
  }

  test.each([
    [", then a disk conflict and a snapshot naming no id at that path with no file time,", "untimed"],
    [",", "none"],
  ] as const)("a move on its way heard on a live board's socket and its session's lookup echoed at the old path with no file time%s then a peer's update naming a new element and blue at a later version and a clean flush naming a file time: until the no-file bound the tab keeps its version and file time, the board is handed nothing and nothing is pushed, and past it the tab reads the update's version and the flush's file time and the board is last handed the new element with blue", async (_case, fan) => {
    const { tab, canvas, lookup, before } = heldOnLookup(fan);
    peerUpdateThenFlush(lookup);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS / 2);
    const inWait = shown(tab, canvas, lookup);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS * 3);
    const last = canvas.updates.at(-1);

    expect({ inWait, after: tokens(tab), handed: { elements: last?.elements.map((el) => el.id), appState: last?.appState } })
      .toEqual({ inWait: before, after: [3, "123000"], handed: { elements: ["later"], appState: BLUE } });
  });

  test("a move on its way heard on a live board's socket and its session's lookup echoed at the old path with no file time, then a peer's update naming a new element and blue at a later version, a clean flush naming a file time and the removal: the tab is marked missing with no version and no file time, and the board is never handed the new element", async () => {
    const { tab, canvas, lookup } = heldOnLookup("none");
    peerUpdateThenFlush(lookup);
    lookup.frame({ type: "removed" });
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS * 3);
    const handedLater = [...canvas.snapshots, ...canvas.updates].some((f) => f.elements.some((el) => el.id === "later"));

    expect({ missing: readTab(tab.id)?.fileMissing != null, tokens: tokens(tab), handedLater }).toEqual({ missing: true, tokens: [null, null], handedLater: false });
  });

  test("a move on its way heard on a live board's socket and its session's lookup echoed at the old path with no file time, then a peer's update naming a new element and blue at a later version and a clean flush naming a file time, then the grid picked on the board: nothing is pushed until the no-file bound, and past it the lookup is offered blue with the grid", async () => {
    const { canvas, lookup } = heldOnLookup("none");
    peerUpdateThenFlush(lookup);
    pick(canvas, GRID);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS / 2);
    const inWait = pushedOn(lookup);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS * 3);

    expect({ inWait, after: pushedOn(lookup) }).toEqual({ inWait: [], after: [{ ...BLUE, ...GRID }] });
  });

  /// Every snapshot and update the board is handed from now on, in the order it is handed them: the kind, the ids of the elements and the appState.
  function handsFrom(canvas: FakeCanvas): () => { kind: string; elements: string[]; appState: WireAppState | undefined }[] {
    const snapshots = vi.spyOn(canvas, "applySnapshot");
    const updates = vi.spyOn(canvas, "applyUpdate");
    return () => [
      ...snapshots.mock.calls.map(([elements, appState], i) =>
        [snapshots.mock.invocationCallOrder[i]!, { kind: "snapshot", elements: elements.map((el) => el.id as string), appState }] as const),
      ...updates.mock.calls.map(([f], i) =>
        [updates.mock.invocationCallOrder[i]!, { kind: "update", elements: f.elements.map((el) => el.id as string), appState: f.appState }] as const),
    ].sort((a, b) => a[0] - b[0]).map(([, hand]) => hand);
  }

  test("a move on its way heard on a live board's socket and its session's lookup echoed at the old path with no file time, then a peer's update naming a new element and blue at a later version and a clean flush naming a file time: past the no-file bound the board is handed the lookup's snapshot and then the update over it", async () => {
    const { canvas, lookup } = heldOnLookup("none");
    const hands = handsFrom(canvas);
    peerUpdateThenFlush(lookup);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS / 2);
    const inWait = hands().length;
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS * 3);

    expect({ inWait, pastBound: hands().slice(inWait) }).toEqual({
      inWait: 0,
      pastBound: [
        { kind: "snapshot", elements: [], appState: WHITE },
        { kind: "update", elements: ["later"], appState: BLUE },
      ],
    });
  });

  test("a move on its way heard on a live board's socket and its session's lookup echoed at the old path with no file time, then a peer's update naming a new element and blue at a later version, a clean flush naming a file time, and a snapshot naming no id at that path with no file time at a later version still: past the no-file bound the tab reads that snapshot's version and no file time (control)", async () => {
    const { tab, lookup } = heldOnLookup("none");
    peerUpdateThenFlush(lookup);
    lookup.frame(sceneSnapshot([], { path: A, appState: WHITE, mtime_ns: null, version: 4 }));
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS * 3);

    expect(tokens(tab)).toEqual([4, null]);
  });

  test.each([
    ["a disk conflict and a snapshot naming no id at that path with a file time, which the lookup takes at once, then", "timed", false],
    ["a disk conflict and a snapshot naming no id at that path with no file time, then past the no-file bound", "untimed", true],
  ] as const)("a move on its way heard on a live board's socket and its session's lookup echoed at the old path with no file time, then %s a peer's update naming a new element and blue at a later version and a clean flush naming a file time: the tab reads the update's version and the flush's file time (control)", async (_case, fan, waitOut) => {
    const { tab, lookup } = heldOnLookup(fan);
    if (waitOut) await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS * 3);
    peerUpdateThenFlush(lookup);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS * 3);

    expect(tokens(tab)).toEqual([3, "123000"]);
  });

  test("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal, then the grid picked on the board, a Cmd+S that waits on the board's flush, and a peer's blue and then green at later versions: nothing is pushed until the no-file bound, and past it one push goes out, carrying green with the grid, and the board is last handed green with the grid", async () => {
    const tab = installBoard();
    const { canvas, sock } = liveBoard(tab);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: WHITE, mtime_ns: null, version: 2 }));
    const hands = handsFrom(canvas);
    await vi.advanceTimersByTimeAsync(1_000);
    pick(canvas, GRID);
    let saved = false;
    void saveTabByPerson(readTab(tab.id)!).then(() => { saved = true; });
    await vi.advanceTimersByTimeAsync(0);
    next.frame({ type: "update", version: 3, elements: [], appState: BLUE });
    next.frame({ type: "update", version: 4, elements: [], appState: GREEN });
    await vi.advanceTimersByTimeAsync(1_000);
    const inWait = pushedOn(next);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS - 2_000 + 100);
    expect(saved, "fixture: the Cmd+S still waits on the board's flush past the no-file bound").toBe(false);

    expect({ inWait, pastBound: pushedOn(next), shown: hands().at(-1)?.appState })
      .toEqual({ inWait: [], pastBound: [{ ...GREEN, ...GRID }], shown: { ...GREEN, ...GRID } });
  });

  /// A live board with red picked and that push acked as changing the scene and not yet written, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then, where `peerUpdate`, a peer's update naming a new element and green at version 4 on that socket, and, where `flushed`, a clean flush naming a file time there; then the board leaves for Source, blue is typed there and a Cmd+S is sent: the files route, the tab, the next socket, the file time the tab had before the loss, the tab's version as the board left, and on the Cmd+S's turn whether the socket stayed, the writes and the file times they name, whether the person is asked and the save line.
  async function sourceSaveAcrossHold(flushed: boolean, peerUpdate = false) {
    const route = filesRoute(WRITTEN);
    const tab = installBoard();
    const { canvas, sock } = liveBoard(tab);
    const tokenAtLoss = readTab(tab.id)?.savedMtimeNs;
    pick(canvas, RED);
    sock.frame({ type: "push-ok", changed: true, version: 2 });
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: WHITE, mtime_ns: null, version: 3 }));
    if (peerUpdate) next.frame({ type: "update", version: 4, elements: [sceneElement("peer")], appState: GREEN });
    if (flushed) next.frame({ type: "flush", dirty: false, mtime_ns: "123000" });
    toSource(tab);
    const kept = !next.closedByClient;
    const versionAtRelease = readTab(tab.id)?.authorityVersion;
    typeBlue(tab);
    void saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    const atSave = { kept, puts: [...route.puts], tokens: [...route.tokens], asked: confirmState.open, line: readTab(tab.id)?.saveError ?? null };
    return { route, tab, next, tokenAtLoss, versionAtRelease, atSave };
  }

  test("a live board's pick acked as changing the scene and not yet written, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then a clean flush naming a file time on that socket, and the board left for Source: no socket is kept, and the first Cmd+S of the text typed there writes it at once naming the flush's file time, with no save line and no question", async () => {
    const { atSave } = await sourceSaveAcrossHold(true);

    expect(atSave).toEqual({ kept: false, puts: [{ path: A, text: BLUE_TEXT }], tokens: ["123000"], asked: false, line: null });
  });

  test("a live board's pick acked as changing the scene and not yet written, its socket lost and the next one's echoed first snapshot with no file time held for the removal, with no flush on that socket, and the board left for Source: the socket stays for the pick's flush, so the first Cmd+S of the text typed there writes nothing and says the live push is not confirmed; once the socket's wait ends with no flush it is closed and the tab reads unsaved, and the next Cmd+S writes the text naming the file time the tab had before the loss (control)", async () => {
    const { route, tab, next, tokenAtLoss, atSave } = await sourceSaveAcrossHold(false);
    await vi.advanceTimersByTimeAsync(10_000);
    const afterWait = { open: !next.closedByClient, unsaved: markedUnsaved(tab), puts: route.puts.length };
    await cmdS(tab);

    expect({ atSave, afterWait, puts: route.puts, tokens: route.tokens }).toEqual({
      atSave: { kept: true, puts: [], tokens: [], asked: false, line: UNRESOLVED_LIVE_PUSH_REASON },
      afterWait: { open: false, unsaved: true, puts: 0 },
      puts: [{ path: A, text: BLUE_TEXT }],
      tokens: [tokenAtLoss],
    });
  });

  test("a live board's pick acked as changing the scene and not yet written, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then a peer's update naming a new element at a later version on that socket, and the board left for Source: no socket is kept and the tab names the update's version, the first Cmd+S of the text typed there writes it at once naming the file time the tab had before the loss, with no save line and no question, and no later Cmd+S names the file time of a clean flush that comes on that socket afterwards", async () => {
    const { route, tab, next, tokenAtLoss, versionAtRelease, atSave } = await sourceSaveAcrossHold(false, true);
    next.frame({ type: "flush", dirty: false, mtime_ns: "456000" });
    await vi.advanceTimersByTimeAsync(10_000);
    await cmdS(tab);

    expect({ versionAtRelease, atSave, tokens: route.tokens }).toEqual({
      versionAtRelease: 4,
      atSave: { kept: false, puts: [{ path: A, text: BLUE_TEXT }], tokens: [tokenAtLoss], asked: false, line: null },
      tokens: [tokenAtLoss, "2000000000"],
    });
  });

  test("a live board's pick acked as changing the scene and not yet written, its socket lost and the next one's echoed first snapshot with no file time held for the removal, with no frame behind it, and the board left for Source: the socket stays for the pick's flush, so the first Cmd+S of the text typed there writes nothing and says the live push is not confirmed, and once a clean flush comes on that socket the next Cmd+S writes the text naming that flush's file time (control)", async () => {
    const { route, tab, next, versionAtRelease, atSave } = await sourceSaveAcrossHold(false);
    next.frame({ type: "flush", dirty: false, mtime_ns: "456000" });
    await vi.advanceTimersByTimeAsync(10_000);
    await cmdS(tab);

    expect({ versionAtRelease, atSave, tokens: route.tokens }).toEqual({
      versionAtRelease: 2,
      atSave: { kept: true, puts: [], tokens: [], asked: false, line: UNRESOLVED_LIVE_PUSH_REASON },
      tokens: ["456000"],
    });
  });

  /// The board mirrors each scene it is handed into its tab's text at its next render, 200 ms on, as the real canvas does: the text's elements with the handed ones laid over them, or in place of them for a snapshot, and the handed appState.
  function mirrorsHands(tab: FileTab, session: SceneSession, canvas: FakeCanvas): void {
    const mirror = (elements: WireElement[], appState: WireAppState | undefined, replace: boolean) => setTimeout(() => {
      const scene = JSON.parse(readTab(tab.id)!.content) as { elements: WireElement[]; appState: WireAppState };
      const byId = new Map((replace ? [] : scene.elements).map((el) => [el.id, el]));
      for (const el of elements) byId.set(el.id, el);
      setTabContent(readTab(tab.id)!, JSON.stringify({ ...scene, elements: [...byId.values()], appState: appState ?? scene.appState }));
      session.bufferMirrored();
    }, 200);
    const applySnapshot = canvas.applySnapshot.bind(canvas);
    canvas.applySnapshot = (elements, appState, files) => {
      applySnapshot(elements, appState, files);
      mirror(elements, appState, true);
    };
    const applyUpdate = canvas.applyUpdate.bind(canvas);
    canvas.applyUpdate = (f) => {
      applyUpdate(f);
      mirror(f.elements, f.appState, false);
    };
  }

  /// What the authority holds: whether its session is live, its version and file time, and whether its scene and its file hold the peer's element.
  type Authority = { live: boolean; version: number; mtimeNs: string | null; scene: boolean; file: boolean };

  /// Whether a drawing's text holds the peer's element.
  const holdsPeer = (text: string) => (JSON.parse(text) as { elements: WireElement[] }).elements.some((el) => el.id === "peer");

  /// The files route as `authority` judges a write: a live session takes one that names its version and its file time, the disk one that names the file's time, and any other is refused as the conflict. Each write: whether it landed, whether its text holds the peer's element, and whether it landed without that element over an authority that holds it. A write that lands is what the authority holds from then on.
  function authorityRoute(authority: Authority): { landed: boolean; peer: boolean; over: boolean }[] {
    const writes: { landed: boolean; peer: boolean; over: boolean }[] = [];
    setFetchImpl(async (input, init) => {
      if (init?.method !== "PUT") return new Response("{}", { status: 200 });
      const query = new URL(input, "http://page.test").searchParams;
      const peer = holdsPeer(String(init.body));
      const landed = authority.mtimeNs !== null && query.get("expected_mtime_ns") === authority.mtimeNs &&
        (!authority.live || query.get("authority_version") === String(authority.version));
      writes.push({ landed, peer, over: landed && !peer && (authority.live ? authority.scene : authority.file) });
      if (landed) Object.assign(authority, { mtimeNs: "2000000000", version: authority.version + (authority.live ? 1 : 0), scene: peer, file: peer });
      const answer = landed
        ? { status: 200, body: { mtime: 2, mtime_ns: "2000000000", ...(authority.live ? { authority_version: authority.version } : {}) } }
        : conflict(false);
      return new Response(JSON.stringify(answer.body), { status: answer.status, headers: { "content-type": "application/json" } });
    });
    return writes;
  }

  /// A live board whose text mirrors what it is handed (`mirrorsHands`), with red picked and that push acked as changing the scene and not yet written where `picked`, its socket lost and the next one's echoed first snapshot with no file time held for the removal at version 3; then on that socket, 800 ms apart as the server's flush debounce spaces them, each of `held`: "update", a peer's update naming a new element at version 4; "flush", a clean flush naming a file time; "dirty", a dirty flush naming another. The files route judges writes as that authority does (`authorityRoute`): the tab, the next socket, the authority and its writes.
  async function peerChangeHeld(held: ("update" | "flush" | "dirty")[], picked = false) {
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    mirrorsHands(tab, session, canvas);
    const authority: Authority = { live: true, version: 0, mtimeNs: null, scene: false, file: false };
    const writes = authorityRoute(authority);
    if (picked) {
      pick(canvas, RED);
      sock.frame({ type: "push-ok", changed: true, version: 2 });
    }
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: WHITE, mtime_ns: null, version: 3 }));
    authority.version = 3;
    for (const frame of held) {
      if (frame === "update") {
        next.frame({ type: "update", version: 4, elements: [sceneElement("peer")], appState: GREEN });
        Object.assign(authority, { version: 4, scene: true });
      } else {
        const mtimeNs = frame === "flush" ? "123000" : "124000";
        next.frame({ type: "flush", dirty: frame === "dirty", mtime_ns: mtimeNs });
        Object.assign(authority, { mtimeNs, file: authority.scene });
      }
      await vi.advanceTimersByTimeAsync(800);
    }
    return { tab, next, authority, writes };
  }

  /// The person types blue in Source over the tab's text, keeping its elements.
  function typeBlueOver(tab: FileTab): void {
    const scene = JSON.parse(readTab(tab.id)!.content) as Record<string, unknown>;
    expect(setTabContentByPerson(readTab(tab.id)!, JSON.stringify({ ...scene, appState: BLUE }))).toBe("applied");
  }

  /// What the writes of the tab's text came to: how many put it without the peer's element over an authority that holds it, and whether the person was asked about the tab as the conflict or a write holding that element landed.
  const peerOutcome = (tab: FileTab, writes: { landed: boolean; peer: boolean; over: boolean }[]) => ({
    over: writes.filter((w) => w.over).length,
    settled: (conflictDialog.open && conflictDialog.tabId === tab.id) || writes.some((w) => w.landed && w.peer),
  });

  test("a live board whose text mirrors what it is handed, its pick acked as changing the scene and not yet written, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then a peer's update naming a new element at a later version and, as the server's flush debounce runs, a dirty flush naming a file time on that socket, and the board left for Source: the first Cmd+S of the text typed there over the tab's text is asked as the conflict or writes the new element, and no write puts that text without it over the session that holds it", async () => {
    const { tab, writes } = await peerChangeHeld(["update", "dirty"], true);
    toSource(tab);
    typeBlueOver(tab);
    await cmdS(tab);

    expect(peerOutcome(tab, writes)).toEqual({ over: 0, settled: true });
  });

  /// A live board, with red picked and that push acked as changing the scene and not yet written where `picked`, its socket lost and the next one's echoed first snapshot with no file time held for the removal at version 3, then `held` on that socket: the files route, the tab, the next socket and the file time the tab had before the loss.
  function framesHeldOnNextSocket(held: Record<string, unknown>[], picked = true) {
    const route = filesRoute(WRITTEN);
    const tab = installBoard();
    const { canvas, sock } = liveBoard(tab);
    const tokenAtLoss = readTab(tab.id)?.savedMtimeNs;
    if (picked) {
      pick(canvas, RED);
      sock.frame({ type: "push-ok", changed: true, version: 2 });
    }
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: WHITE, mtime_ns: null, version: 3 }));
    for (const f of held) next.frame(f);
    return { route, tab, next, tokenAtLoss };
  }

  /// What the tab says of its file: the file time and version a save names, its save line, and whether it reads unsaved.
  const tabWord = (tab: FileTab) =>
    ({ token: readTab(tab.id)?.savedMtimeNs, version: readTab(tab.id)?.authorityVersion, line: readTab(tab.id)?.saveError ?? null, unsaved: markedUnsaved(tab) });

  const HELD_CLEAN_FLUSH = { type: "flush", dirty: false, mtime_ns: "123000" };
  const HELD_FLUSH_ERROR = { type: "flush", dirty: true, error: "disk full" };

  test("a live board's pick acked as changing the scene and not yet written, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then a clean flush naming a file time on that socket, and the server closes the session: the tab names the flush's file time and reads saved with no save line, and its Cmd+S writes at once naming that file time, with no question", async () => {
    const { route, tab, next } = framesHeldOnNextSocket([HELD_CLEAN_FLUSH]);
    next.frame({ type: "closed" });
    const atClose = tabWord(tab);
    await cmdS(tab);

    expect({ atClose, tokens: route.tokens, asked: confirmState.open })
      .toEqual({ atClose: { token: "123000", version: 2, line: null, unsaved: false }, tokens: ["123000"], asked: false });
  });

  test("a live board's pick acked as changing the scene and not yet written, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then a clean flush naming a file time on that socket, and the board's id refused there as in use: the board stops with its line and the tab reads unsaved, naming the flush's file time", () => {
    const { tab, next } = framesHeldOnNextSocket([HELD_CLEAN_FLUSH]);
    next.frame({ type: "error", reason: "client-id-in-use", message: "the id is in use" });

    expect(tabWord(tab)).toEqual({ token: "123000", version: 2, line: BOARD_STOPPED_REASON, unsaved: true });
  });

  test("a live board's pick acked as changing the scene and not yet written, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then a clean flush naming a file time on that socket, and that socket lost before the no-file bound: from the loss on the tab names the flush's file time, with no save line", () => {
    const { tab, next } = framesHeldOnNextSocket([HELD_CLEAN_FLUSH]);
    next.closeFromServer(1006);

    expect(tabWord(tab)).toEqual({ token: "123000", version: 2, line: null, unsaved: false });
  });

  test("a live board's pick acked as changing the scene and not yet written, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then a flush on that socket that says the server could not write the scene, and the removal: the tab is marked missing, reads unsaved and its save line says the server could not write it", () => {
    const { tab, next } = framesHeldOnNextSocket([HELD_FLUSH_ERROR]);
    next.frame({ type: "removed" });

    expect({ missing: readTab(tab.id)?.fileMissing != null, line: tabWord(tab).line, unsaved: tabWord(tab).unsaved })
      .toEqual({ missing: true, line: "the server could not write it (disk full)", unsaved: true });
  });

  test("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal, then a peer's update naming a new element at a later version on that socket, and the server refuses the board's scene there for good as too large: the tab names the update's version, reads unsaved and its save line says the server did not confirm writing the scene", () => {
    const { tab, next, tokenAtLoss } = framesHeldOnNextSocket([{ type: "update", version: 4, elements: [sceneElement("peer")], appState: GREEN }], false);
    next.frame({ type: "error", reason: "doc-too-large", message: "too large" });

    expect(tabWord(tab)).toEqual({ token: tokenAtLoss, version: 4, line: DOC_SAVE_SENTENCES.stoppedUnwritten, unsaved: true });
  });

  test("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal, then a peer's update naming a new element at a later version on that socket, and the server closes the session: the tab names the update's version, reads unsaved and its save line says the server did not confirm writing the scene", () => {
    const { tab, next, tokenAtLoss } = framesHeldOnNextSocket([{ type: "update", version: 4, elements: [sceneElement("peer")], appState: GREEN }], false);
    next.frame({ type: "closed" });

    expect(tabWord(tab)).toEqual({ token: tokenAtLoss, version: 4, line: DOC_SAVE_SENTENCES.stoppedUnwritten, unsaved: true });
  });

  test("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal, then a peer's update at a later version on that socket; past the no-file bound a stroke on the board and its Cmd+S, then another stroke before the first one's push is acked: at the ack the Save's wait has the board push the later stroke (control)", async () => {
    filesRoute(WRITTEN);
    const tab = installBoard();
    const { canvas, sock } = liveBoard(tab);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: WHITE, mtime_ns: null, version: 2 }));
    next.frame({ type: "update", version: 3, elements: [], appState: BLUE });
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 100);
    const pastBound = next.frames("push").length;
    canvas.pending = [sceneElement("stroke")];
    void saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    canvas.pending = [sceneElement("later")];
    next.frame({ type: "push-ok", changed: true, version: 4 });
    await vi.advanceTimersByTimeAsync(0);

    expect({ pastBound, pushed: next.frames("push").map((f) => (f.elements as WireElement[]).map((el) => el.id)) })
      .toEqual({ pastBound: 0, pushed: [["stroke"], ["later"]] });
  });

  test("a live board whose text mirrors what it is handed, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then a peer's update naming a new element at a later version and, as the server's flush debounce runs, a clean flush naming a file time on that socket, and the board left for Source: the first Cmd+S of the text typed there over the tab's text is asked as the conflict or writes the new element, and no write puts that text without it over the session that holds it", async () => {
    const { tab, writes } = await peerChangeHeld(["update", "flush"]);
    toSource(tab);
    typeBlueOver(tab);
    await cmdS(tab);

    expect(peerOutcome(tab, writes)).toEqual({ over: 0, settled: true });
  });

  test("a live board whose text mirrors what it is handed, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then a peer's update naming a new element at a later version and, as the server's flush debounce runs, a clean flush naming a file time on that socket, and the server closes the session: the first Cmd+S of the text typed over the tab's text is asked as the conflict or writes the new element, and no write puts that text without it over the file that holds it", async () => {
    const { tab, next, authority, writes } = await peerChangeHeld(["update", "flush"]);
    next.frame({ type: "closed" });
    authority.live = false;
    typeBlueOver(tab);
    await cmdS(tab);

    expect(peerOutcome(tab, writes)).toEqual({ over: 0, settled: true });
  });

  test("a live board whose text mirrors what it is handed, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then a clean flush naming a file time and, as the server's flush debounce runs, a peer's update naming a new element at a later version on that socket, and the board left for Source: the first Cmd+S of the text typed there over the tab's text is asked as the conflict or writes the new element, and no write puts that text without it over the session that holds it", async () => {
    const { tab, writes } = await peerChangeHeld(["flush", "update"]);
    toSource(tab);
    typeBlueOver(tab);
    await cmdS(tab);

    expect(peerOutcome(tab, writes)).toEqual({ over: 0, settled: true });
  });

  /// A live board's socket lost and a Cmd+S of a text typed on the board, which waits on the board's flush while the session reconnects; a second on, the next socket's echoed first snapshot with no file time held for the removal, then `held` on that socket; the Save's wait ends before the no-file bound and its write of the text lands, and past the bound: what the tab says of its file (`tabWord`) and whether it reads saved.
  async function savedAcrossHold(held: Record<string, unknown>[]) {
    filesRoute(WRITTEN);
    const tab = installBoard();
    const { sock } = liveBoard(tab);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(1_000);
    next.frame(echoedSnapshot(next, [], { appState: WHITE, mtime_ns: null, version: 3 }));
    for (const f of held) next.frame(f);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS);
    await saving;
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS);
    return { ...tabWord(tab), saved: readTab(tab.id)?.content === readTab(tab.id)?.saved };
  }

  test("a live board's socket lost and a Cmd+S that waits on the board's flush while it reconnects, the next socket's echoed first snapshot with no file time held for the removal and a flush on that socket that says the server could not write the scene, then the Save's wait ending before the no-file bound and its write of the text landing: the tab reads saved and names the write's file time, with no save line", async () => {
    expect(await savedAcrossHold([HELD_FLUSH_ERROR])).toEqual({ token: "2000000000", version: null, line: null, unsaved: false, saved: true });
  });

  test("a live board's socket lost and a Cmd+S that waits on the board's flush while it reconnects, the next socket's echoed first snapshot with no file time held for the removal with nothing behind it, then the Save's wait ending before the no-file bound and its write of the text landing: the tab reads saved and names the write's file time, with no save line (control)", async () => {
    expect(await savedAcrossHold([])).toEqual({ token: "2000000000", version: null, line: null, unsaved: false, saved: true });
  });

  test("a live board whose authority holds a disk conflict, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then a flush on that socket that says the server could not write the scene, Reload from disk resolving the conflict before the no-file bound, and the board left for Source: the tab names the answer's file time and version and reads saved, with no save line", async () => {
    filesRoute(WRITTEN);
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(TOOK_DISK);
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE, conflicted: true }));
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: WHITE, mtime_ns: null, version: 3 }));
    next.frame(HELD_FLUSH_ERROR);
    await reloadFromDisk(tab);
    toSource(tab);

    expect({ ...tabWord(tab), saved: readTab(tab.id)?.content === readTab(tab.id)?.saved })
      .toEqual({ token: "4000000000", version: 4, line: null, unsaved: false, saved: true });
  });

  /// The tab's save line and whether it reads unsaved.
  const lineAndMark = (tab: FileTab) => ({ line: tabWord(tab).line, unsaved: tabWord(tab).unsaved });

  test("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal, then a flush on that socket that says the server could not write the scene, and a dirty snapshot naming no id at that path with a file time, as a resolution in any window sends one: the tab reads unsaved and its save line says the server could not write it, until a clean flush says the scene is written", () => {
    const { tab, next } = framesHeldOnNextSocket([HELD_FLUSH_ERROR], false);
    next.frame(sceneSnapshot([], { path: A, appState: WHITE, version: 4, mtime_ns: "125000", dirty: true }));
    const atSnapshot = lineAndMark(tab);
    next.frame({ type: "flush", dirty: false, mtime_ns: "126000" });

    expect({ atSnapshot, afterFlush: lineAndMark(tab) }).toEqual({
      atSnapshot: { line: "the server could not write it (disk full)", unsaved: true },
      afterFlush: { line: null, unsaved: false },
    });
  });

  test("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal, then a flush on that socket that says the server could not write the scene, and a snapshot naming no id at that path with no file time, as a resolution in any window sends one: past the no-file bound the tab reads unsaved and its save line says the server could not write it", async () => {
    const { tab, next } = framesHeldOnNextSocket([HELD_FLUSH_ERROR], false);
    next.frame(sceneSnapshot([], { path: A, appState: WHITE, version: 4, mtime_ns: null }));
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 100);

    expect(lineAndMark(tab)).toEqual({ line: "the server could not write it (disk full)", unsaved: true });
  });

  /// A live board whose text mirrors what it is handed (`mirrorsHands`), the files route judging writes as its authority does (`authorityRoute`), and its socket lost and the next one dialed and greeted: the tab, the board, the next socket, the authority and its writes.
  function mirroredBoardReconnecting() {
    const tab = installBoard();
    const { session, canvas, sock } = liveBoard(tab);
    mirrorsHands(tab, session, canvas);
    const authority: Authority = { live: true, version: 0, mtimeNs: null, scene: false, file: false };
    const writes = authorityRoute(authority);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    return { tab, canvas, next, authority, writes };
  }

  /// A Cmd+S of a text typed on the board, which waits on the board's flush.
  function saveTypedOnBoard(tab: FileTab): void {
    readTab(tab.id)!.content = BLUE_TEXT;
    void saveTabByPerson(readTab(tab.id)!);
  }

  /// The authority acks each push on `sock` it has not acked yet, as changing its scene at its next version.
  function acksPushes(sock: FakeSceneSocket, authority: Authority, acked: { pushes: number }): void {
    for (; acked.pushes < sock.frames("push").length; acked.pushes += 1) {
      authority.version += 1;
      sock.frame({ type: "push-ok", changed: true, version: authority.version });
    }
  }

  test("a live board whose text mirrors what it is handed, its socket lost and a Cmd+S that waits on the board's flush while it reconnects, the next socket's echoed first snapshot with no file time held for the removal and a flush on that socket that says the server could not write the scene, then before either wait ends a dirty snapshot naming no id at that path with a file time and a peer's new element, as a resolution in any window sends one: no write puts the tab's text without that element over the session that holds it, and the person is asked as the conflict or a write holding it lands", async () => {
    const { tab, next, authority, writes } = mirroredBoardReconnecting();
    saveTypedOnBoard(tab);
    await vi.advanceTimersByTimeAsync(1_000);
    next.frame(echoedSnapshot(next, [], { appState: WHITE, mtime_ns: null, version: 3 }));
    authority.version = 3;
    await vi.advanceTimersByTimeAsync(800);
    next.frame(HELD_FLUSH_ERROR);
    await vi.advanceTimersByTimeAsync(800);
    Object.assign(authority, { version: 4, mtimeNs: "125000", scene: true });
    next.frame(sceneSnapshot([sceneElement("peer")], { path: A, appState: WHITE, version: 4, mtime_ns: "125000", dirty: true }));
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS * 2);

    expect(peerOutcome(tab, writes)).toEqual({ over: 0, settled: true });
  });

  test("a live board whose text mirrors what it is handed, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then the grid picked on the board, a Cmd+S that waits on the board's flush and, as the server's flush debounce runs, a dirty flush naming a file time, a peer's update naming a new element at a later version and a flush that says the server could not write the scene on that socket: once the no-file bound takes them and the board's push is acked, no write puts the tab's text without that element over the session that holds it, and the person is asked as the conflict or a write holding it lands", async () => {
    const { tab, canvas, next, authority, writes } = mirroredBoardReconnecting();
    next.frame(echoedSnapshot(next, [], { appState: WHITE, mtime_ns: null, version: 3 }));
    authority.version = 3;
    pick(canvas, GRID);
    await vi.advanceTimersByTimeAsync(500);
    saveTypedOnBoard(tab);
    await vi.advanceTimersByTimeAsync(300);
    authority.mtimeNs = "124000";
    next.frame({ type: "flush", dirty: true, mtime_ns: "124000" });
    await vi.advanceTimersByTimeAsync(800);
    Object.assign(authority, { version: 4, scene: true });
    next.frame({ type: "update", version: 4, elements: [sceneElement("peer")], appState: GREEN });
    await vi.advanceTimersByTimeAsync(800);
    next.frame(HELD_FLUSH_ERROR);
    await vi.advanceTimersByTimeAsync(1_700);
    acksPushes(next, authority, { pushes: 0 });
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS * 2);

    expect(peerOutcome(tab, writes)).toEqual({ over: 0, settled: true });
  });

  test("a live board's socket lost and a Cmd+S that waits on the board's flush while it reconnects, the next socket's echoed first snapshot with no file time held for the removal and a flush on that socket that says the server could not write the scene, then the Save's wait ending before the no-file bound and its write of the text landing as the server closes that socket: once it is closed the tab names the write's file time and reads saved, with no save line", async () => {
    const route = filesRoute(WRITTEN, true);
    const tab = installBoard();
    const { sock } = liveBoard(tab);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(1_000);
    next.frame(echoedSnapshot(next, [], { appState: WHITE, mtime_ns: null, version: 3 }));
    next.frame(HELD_FLUSH_ERROR);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS - 1_000 + 100);
    expect(route.puts.length, "fixture: the Save's write is out").toBe(1);
    // The server's close of the socket is under way: it is closing, and its close is not heard yet.
    next.readyState = WebSocket.CLOSING;
    route.release();
    await saving;
    next.closeFromServer(1006);

    expect({ ...tabWord(tab), saved: readTab(tab.id)?.content === readTab(tab.id)?.saved })
      .toEqual({ token: "2000000000", version: null, line: null, unsaved: false, saved: true });
  });

  /// A board whose authority holds a disk conflict where `conflicted`, its socket lost and the next one's echoed first snapshot with no file time held for the removal at version 2, holding an element the board never had, then `held` on that socket: the tab, the board, its session and the next socket.
  function staleSnapshotHeld(held: Record<string, unknown>[], conflicted = false) {
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE, conflicted }));
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [sceneElement("stale")], { appState: WHITE, mtime_ns: null, version: 2 }));
    for (const f of held) next.frame(f);
    return { tab, canvas, session, next };
  }

  /// What the tab says of its file (`tabWord`) and whether it reads saved.
  const savedWord = (tab: FileTab) => ({ ...tabWord(tab), saved: readTab(tab.id)?.content === readTab(tab.id)?.saved });

  test("a buffered update on the closing socket cannot regress a fallback write's version", async () => {
    const route = filesRoute({ status: 200, body: { mtime: 4, mtime_ns: "4000000000", authority_version: 10 } }, true);
    const { tab, canvas, session, next } = staleSnapshotHeld([]);
    session.degrade();
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts).toEqual([{ path: A, text: BLUE_TEXT }]);
    next.readyState = WebSocket.CLOSING;
    route.release();
    await saving;
    const landed = savedWord(tab);
    expect(landed.version).toBe(10);
    const from = canvas.updates.length;
    next.frame({ type: "update", version: 3, elements: [sceneElement("stale")] });
    next.closeFromServer(1006);

    expect(savedWord(tab)).toEqual(landed);
    expect(canvas.updates.slice(from)).toEqual([]);
  });

  test("closing a socket cancels the held snapshot's timer and arms only the redial", () => {
    const { next } = staleSnapshotHeld([]);
    const armed = vi.getTimerCount();
    next.closeFromServer(1006);
    expect(vi.getTimerCount()).toBe(armed);
    expect(nextDial()).not.toBe(next);
  });

  /// After a write or a resolution's answer landed as the server closes `next`, with `armed` timers armed just before it: how many timers the landing ended, what the tab says of its file (`savedWord`) at the landing, once the no-file bound has passed with the close not yet heard and once the close is heard, the snapshots the board was handed meanwhile, the writes put since the landing, and the sockets dialed once the close is heard.
  async function pastBoundThenClosed(tab: FileTab, canvas: FakeCanvas, next: FakeSceneSocket, puts: () => number, armed: number) {
    const ended = armed - vi.getTimerCount();
    const landed = savedWord(tab);
    const handed = canvas.snapshots.length;
    const written = puts();
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 100);
    const pastBound = savedWord(tab);
    const meanwhile = { handed: canvas.snapshots.length - handed, written: puts() - written };
    const dials = sceneSockets.length;
    next.closeFromServer(1006);
    const closed = savedWord(tab);
    nextDial();
    return { ended, landed, pastBound, closed, ...meanwhile, dialed: sceneSockets.length - dials };
  }

  test.each([
    ["", []],
    [", then a flush on that socket that says the server could not write the scene", [HELD_FLUSH_ERROR]],
  ] as const)("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal%s; the session degraded and its Cmd+S of a text written as the server closes that socket, naming the version the session holds the text at, and the no-file bound passing before the close is heard: the write ends the wait for the removal and its bound, the tab keeps the write's file time and version and reads saved, the board is handed nothing and nothing more is written, and once the close is heard the session dials again", async (_held, held) => {
    const route = filesRoute({ status: 200, body: { mtime: 4, mtime_ns: "4000000000", authority_version: 10 } }, true);
    const { tab, canvas, session, next } = staleSnapshotHeld([...held]);
    session.degrade();
    readTab(tab.id)!.content = BLUE_TEXT;
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts.length, "fixture: the Save's write is out").toBe(1);
    // The server's close of the socket is under way: it is closing, and its close is not heard yet.
    next.readyState = WebSocket.CLOSING;
    const armed = vi.getTimerCount();
    route.release();
    await saving;
    const word = { token: "4000000000", version: 10, line: null, unsaved: false, saved: true };

    expect(await pastBoundThenClosed(tab, canvas, next, () => route.puts.length, armed))
      .toEqual({ ended: 1, landed: word, pastBound: word, closed: word, handed: 0, written: 0, dialed: 1 });
  });

  test.each([
    ["Reload, answered with the disk's text", "reload", { token: "4000000000", version: 12 }],
    ["Overwrite, answered with the session's text and taken by the session", "overwrite", { token: SCENE_MTIME, version: 0 }],
  ] as const)("a live board whose authority holds a disk conflict, its socket lost and the next one's echoed first snapshot with no file time held for the removal, then the conflict's %s as the server closes that socket, and the no-file bound passing before the close is heard: the answer ends the wait for the removal and its bound, the tab keeps the file time and version it had once the answer was taken and reads saved, the board is handed nothing and nothing is written, and once the close is heard the session dials again", async (_choice, action, tokens) => {
    const route = filesRoute(WRITTEN);
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue((action === "reload"
      ? { ...TOOK_DISK, authority_version: 12 }
      : { path: A, content: SCENE_BUFFER, mtime: 5, mtime_ns: "5000000000", authority_version: 15, disk_conflicted: false, writable: true }) as FileResponse);
    const { tab, canvas, next } = staleSnapshotHeld([], true);
    // The server's close of the socket is under way: it is closing, and its close is not heard yet.
    next.readyState = WebSocket.CLOSING;
    Object.assign(conflictDialog, { open: true, tabId: tab.id, path: readTab(tab.id)!.path, diskConflicted: true });
    const armed = vi.getTimerCount();
    if (action === "reload") await reloadConflictedTab();
    else await overwriteConflictedTab();
    expect(resolve.mock.calls.map((c) => c[1]), "fixture: the resolution was answered").toEqual([action]);
    const word = { ...tokens, line: null, unsaved: false, saved: true };

    expect(await pastBoundThenClosed(tab, canvas, next, () => route.puts.length, armed))
      .toEqual({ ended: 1, landed: word, pastBound: word, closed: word, handed: 0, written: 0, dialed: 1 });
  });

  /// A live board's socket lost and the next one's echoed first snapshot with no file time held for the removal (`staleSnapshotHeld`), then `held` on that socket and no write; that socket closed by the server, with the no-file bound passing first, the socket closing, where `boundFirst`: the snapshots and updates the board was handed from the hold on, what the tab says of its file once the close is heard, and the sockets dialed then.
  async function closedWithFramesHeld(held: Record<string, unknown>[], boundFirst: boolean) {
    filesRoute(WRITTEN);
    const { tab, canvas, next } = staleSnapshotHeld(held);
    const hands = { snapshots: canvas.snapshots.length, updates: canvas.updates.length };
    if (boundFirst) {
      // The server's close of the socket is under way: it is closing, and its close is not heard yet.
      next.readyState = WebSocket.CLOSING;
      await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 100);
    }
    const dials = sceneSockets.length;
    next.closeFromServer(1006);
    const closed = tabWord(tab);
    nextDial();
    return { handed: { snapshots: canvas.snapshots.length - hands.snapshots, updates: canvas.updates.length - hands.updates }, closed, dialed: sceneSockets.length - dials };
  }

  const PEER_UPDATE = { type: "update", version: 4, elements: [sceneElement("peer")], appState: GREEN };
  /// Frames held behind the snapshot, and what the tab says of its file once they are read as the socket goes.
  const HELD_AT_CLOSE = [
    ["a clean flush naming a file time", [HELD_CLEAN_FLUSH], { token: "123000", version: 0, line: null, unsaved: false }],
    ["a peer's update naming a new element at a later version and a clean flush naming a file time", [PEER_UPDATE, HELD_CLEAN_FLUSH], { token: SCENE_MTIME, version: 4, line: null, unsaved: false }],
    ["a flush that says the server could not write the scene", [HELD_FLUSH_ERROR], { token: SCENE_MTIME, version: 0, line: "the server could not write it (disk full)", unsaved: true }],
  ] as const;

  test.each(HELD_AT_CLOSE)("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal, then %s on that socket, and the no-file bound passing as the server closes it, before the close is heard: the board is handed nothing, and once the close is heard the tab says of its file what those frames say, as when the close comes first, and the session dials again", async (_held, held, closed) => {
    expect(await closedWithFramesHeld([...held], true)).toEqual({ handed: { snapshots: 0, updates: 0 }, closed, dialed: 1 });
  });

  test.each(HELD_AT_CLOSE)("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal, then %s on that socket, and the socket lost before the no-file bound: the board is handed nothing, the tab says of its file what those frames say, and the session dials again (control)", async (_held, held, closed) => {
    expect(await closedWithFramesHeld([...held], false)).toEqual({ handed: { snapshots: 0, updates: 0 }, closed, dialed: 1 });
  });
});

describe("a Save that waits on a board's flush as the no-file bound takes the next socket's first snapshot and the frames held behind it", () => {
  /// A peer's update naming a new element at version 3.
  const HELD_UPDATE = { type: "update", version: 3, elements: [sceneElement("peer")] };
  /// A flush that says the server could not write the scene.
  const HELD_ERROR = { type: "flush", dirty: true, error: "disk full" };
  /// A clean flush naming a file time.
  const HELD_CLEAN = { type: "flush", dirty: false, mtime_ns: "123000" };
  /// A dirty flush naming a file time.
  const HELD_DIRTY = { type: "flush", dirty: true, mtime_ns: "124000" };

  /// A live board's socket lost and the next one's echoed first snapshot with no file time held for the removal at version 2; half a second on, with nothing of this window's unconfirmed, the board's flush asked for and a Cmd+S of the tab sent, both waiting while the session reconnects; then `held` on that socket and the no-file bound passing, before the waits' own bound: the files route, the tab, the next socket, and how each wait was answered so far (`waiting` while it is not).
  async function waitedAcrossBound(held: readonly Record<string, unknown>[]) {
    const route = filesRoute(WRITTEN);
    const tab = installBoard();
    const { session, sock } = liveBoard(tab);
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: WHITE, mtime_ns: null, version: 2 }));
    await vi.advanceTimersByTimeAsync(500);
    const answers: { flush: boolean | "waiting"; save: "waiting" | "ended" } = { flush: "waiting", save: "waiting" };
    void session.flush().then((ok) => { answers.flush = ok; });
    void saveTabByPerson(readTab(tab.id)!).then(() => { answers.save = "ended"; });
    await vi.advanceTimersByTimeAsync(0);
    expect({ ...answers }, "fixture: the flush and the Save wait while the session reconnects").toEqual({ flush: "waiting", save: "waiting" });
    for (const f of held) next.frame(f);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS - 500 + 50);
    return { route, tab, next, answers };
  }

  /// The tab's save line and whether it reads unsaved.
  const lineAndMark = (tab: FileTab) => ({ line: readTab(tab.id)?.saveError ?? null, unsaved: markedUnsaved(tab) });

  test.each([
    ["a peer's update naming a new element at a later version and a flush that says the server could not write the scene", [HELD_UPDATE, HELD_ERROR]],
    ["a clean flush naming a file time and a flush that says the server could not write the scene", [HELD_CLEAN, HELD_ERROR]],
    ["a flush that says the server could not write the scene", [HELD_ERROR]],
  ] as const)("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal; with nothing of this window's unconfirmed, the board's flush asked for and a Cmd+S sent, both waiting while the session reconnects; then %s on that socket: past the no-file bound, before the waits' own bound, neither wait is answered, nothing is written, and the tab reads unsaved with the line that says the server could not write it", async (_held, held) => {
    const { route, tab, answers } = await waitedAcrossBound(held);

    expect({ ...answers, puts: route.puts.length, ...lineAndMark(tab) })
      .toEqual({ flush: "waiting", save: "waiting", puts: 0, line: "the server could not write it (disk full)", unsaved: true });
  });

  test("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal; with nothing of this window's unconfirmed, the board's flush asked for and a Cmd+S sent, both waiting while the session reconnects; then a peer's update naming a new element at a later version and a dirty flush naming a file time on that socket: past the no-file bound, before the waits' own bound, neither wait is answered and nothing is written, and a clean flush then answers the flush yes and ends the Save", async () => {
    const { route, tab, next, answers } = await waitedAcrossBound([HELD_UPDATE, HELD_DIRTY]);
    const pastBound = { ...answers };
    next.frame({ type: "flush", dirty: false, mtime_ns: "125000" });
    await vi.advanceTimersByTimeAsync(0);

    expect({ pastBound, afterFlush: { ...answers }, puts: route.puts.length, ...lineAndMark(tab) })
      .toEqual({ pastBound: { flush: "waiting", save: "waiting" }, afterFlush: { flush: true, save: "ended" }, puts: 0, line: null, unsaved: false });
  });

  test.each([
    ["a clean flush naming a file time", [HELD_CLEAN]],
    ["a peer's update naming a new element at a later version and a clean flush naming a file time", [HELD_UPDATE, HELD_CLEAN]],
  ] as const)("a live board's socket lost and the next one's echoed first snapshot with no file time held for the removal; with nothing of this window's unconfirmed, the board's flush asked for and a Cmd+S sent, both waiting while the session reconnects; then %s on that socket: past the no-file bound the flush is answered yes and the Save ends, nothing is written, and the tab is not marked unsaved and has no save line (control)", async (_held, held) => {
    const { route, tab, answers } = await waitedAcrossBound(held);

    expect({ ...answers, puts: route.puts.length, ...lineAndMark(tab) })
      .toEqual({ flush: true, save: "ended", puts: 0, line: null, unsaved: false });
  });
});

describe("a board's claims when a write of its text from Source lands nowhere", () => {
  test.each([
    ["refused as the conflict, its question left unanswered", conflict(false)],
    ["answered with a 503 naming no version", UNFLUSHED_NO_VERSION],
  ] as const)("red picked while the board's socket is down, Source at once with blue typed and its Cmd+S %s, the Source text put back to the saved text, back on the canvas 100 ms after the switch: the next session offers red (control)", async (_case, answer) => {
    const route = filesRoute(answer);
    const tab = installBoard();
    redWhileDownThenSource(tab);
    await cmdS(tab);
    expect(route.puts.length, "fixture: the write went out").toBe(1);
    expect(setTabContentByPerson(readTab(tab.id)!, readTab(tab.id)!.saved)).toBe("applied");
    await vi.advanceTimersByTimeAsync(100);
    const { sock } = backOnCanvas(tab, WHITE);

    expect(pushedOn(sock)).toEqual([{ ...WHITE, ...RED }]);
  });

  test("red picked while the board's socket is down, Source at once with blue typed and its Cmd+S refused as the conflict over the disk's side, then a Reload that takes the disk's scene with no session, back on the canvas 100 ms after the switch: no push carries red, and the board is handed the disk's background", async () => {
    filesRoute(conflict(true));
    const resolve = vi.spyOn(api, "resolveSessionConflict")
      .mockResolvedValue({ path: A, content: DISK_TEXT, mtime: 4, mtime_ns: "4000000000", authority_version: 4 } as FileResponse);
    const tab = installBoard();
    redWhileDownThenSource(tab);
    await cmdS(tab);
    expect(conflictDialog.open && conflictDialog.diskConflicted, "fixture: the question is over the disk's side").toBe(true);
    await reloadConflictedTab();
    await vi.advanceTimersByTimeAsync(100);
    const { canvas } = backOnCanvas(tab, WHITE);

    expect({ resolved: resolve.mock.calls.map((c) => c[1]), content: readTab(tab.id)?.content, ...endOf(canvas) })
      .toEqual({ resolved: ["reload"], content: DISK_TEXT, redPushes: 0, handed: WHITE });
  });
});

/// The resolve route's answer to a Reload that takes the disk's scene, naming the version the session holds it at.
const TOOK_DISK = { path: A, content: DISK_TEXT, mtime: 4, mtime_ns: "4000000000", authority_version: 4, writable: true } as FileResponse;

/// The pushes sent on any socket that carry the person's stroke.
const strokePushes = () => sceneSockets.flatMap((s) => s.frames("push"))
  .filter((f) => (f.elements as WireElement[]).some((el) => el.id === "stroke")).length;

/// The ids of the elements `canvas` was handed, snapshot by snapshot, and of those it holds to offer.
const strokesOn = (canvas: FakeCanvas) => ({
  handed: canvas.snapshots.flatMap((s) => s.elements.map((el) => el.id)),
  pending: canvas.pending.map((el) => el.id),
});

/// A board taken live whose authority holds a disk conflict, with the person's stroke pushed and no answer to it.
function strokeOnTheWire(tab: FileTab): { session: SceneSession; canvas: FakeCanvas; sock: FakeSceneSocket } {
  const session = acquireSceneSession(tab)!;
  const canvas = bindFakeCanvas(session);
  const sock = lastSceneSocket();
  sock.open();
  sock.hello();
  sock.frame(echoedSnapshot(sock, [], { appState: WHITE, conflicted: true }));
  canvas.pending = [sceneElement("stroke")];
  canvas.flushPendingLocal();
  return { session, canvas, sock };
}

/// Reload from disk of the conflicted tab, its question answered yes.
async function reloadFromDisk(tab: FileTab): Promise<void> {
  const reloading = forceReloadFromDisk(tab.id);
  await vi.advanceTimersByTimeAsync(0);
  expect(confirmState.open, "fixture: Reload from disk asks first").toBe(true);
  resolveConfirm(true);
  await reloading;
}

/// A board's stroke pushed with no answer, Reload from disk taking the disk's scene through the board's session where `reload`, then its canvas gone and the board left for Source before the answer, and back on its canvas: whether the session was live with the push on the wire before, the resolutions sent, the pushes that carried the stroke, and what of it the board was handed and holds to offer.
async function strokeAcrossSource(reload: boolean) {
  filesRoute(WRITTEN);
  const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(TOOK_DISK);
  const tab = installBoard();
  const { session, canvas } = strokeOnTheWire(tab);
  const before = { live: sceneSessionFor(tab.id) === session, inFlight: session.closeReading().pushInFlight, strokePushes: strokePushes() };
  if (reload) await reloadFromDisk(tab);
  session.unbindCanvas(canvas);
  toSource(tab);
  const { canvas: back } = backOnCanvas(tab, WHITE);
  return { before, resolved: resolve.mock.calls.map((c) => c[1]), strokePushes: strokePushes(), ...strokesOn(back) };
}

describe("a board's pushes and claims around a Reload", () => {
  test("a stroke's push on the wire with no answer, then Reload from disk takes the disk's scene through the board's session, and its canvas goes and the board leaves for Source before the answer: back on the canvas the stroke is neither handed to the board nor pushed again", async () => {
    expect(await strokeAcrossSource(true)).toEqual({
      before: { live: true, inFlight: true, strokePushes: 1 }, resolved: ["reload"], strokePushes: 1, handed: [], pending: [],
    });
  });

  test("a stroke's push on the wire with no answer, its canvas gone and the board left for Source before the answer: back on the canvas the next session hands the stroke to the board and pushes it again (control)", async () => {
    expect(await strokeAcrossSource(false)).toEqual({
      before: { live: true, inFlight: true, strokePushes: 1 }, resolved: [], strokePushes: 2, handed: ["stroke"], pending: [],
    });
  });

  test("red picked while the board's socket is down, Source at once with blue typed and its Cmd+S held, then a Reload of the tab whose read fails, then the write lands: the tab reads saved, and back on the canvas 100 ms after the switch no push carries red and the board is handed blue", async () => {
    const route = filesRoute(WRITTEN, true);
    const reads = vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(500, "the read failed"));
    const tab = installBoard();
    redWhileDownThenSource(tab);
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.puts, "fixture: the write went out").toEqual([{ path: A, text: BLUE_TEXT }]);
    await reloadTabFromDisk(tab.id);
    const reloaded = { reads: reads.mock.calls.length, content: readTab(tab.id)?.content, loading: readTab(tab.id)?.loading };
    route.release();
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    const saved = readTab(tab.id)?.saved === BLUE_TEXT;
    await vi.advanceTimersByTimeAsync(100);
    const { canvas } = backOnCanvas(tab, BLUE);

    expect({ reloaded, saved, ...endOf(canvas) })
      .toEqual({ reloaded: { reads: 1, content: BLUE_TEXT, loading: false }, saved: true, redPushes: 0, handed: BLUE });
  });

  test("a stroke's push left in doubt by its socket's loss with no canvas bound, then Reload from disk takes the disk's scene while the session dials again: the next socket's first snapshot, holding changes the authority has not written, still judges the push in doubt, and the tab reads unsaved with its change unflushed until a clean flush", async () => {
    filesRoute(WRITTEN);
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(TOOK_DISK);
    const tab = installBoard();
    const { session, canvas, sock } = strokeOnTheWire(tab);
    session.unbindCanvas(canvas);
    sock.closeFromServer(1006);
    const inDoubt = readTab(tab.id)?.unresolvedLivePush === true;
    await reloadFromDisk(tab);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame(echoedSnapshot(next, [], { appState: WHITE, dirty: true }));
    const judged = { unflushed: isLocalUnflushed(tab.id), unsaved: readTab(tab.id)?.unresolvedLiveSave === true };
    next.frame({ type: "flush", dirty: false, mtime_ns: "5000000000" });
    const flushed = { unflushed: isLocalUnflushed(tab.id), unsaved: readTab(tab.id)?.unresolvedLiveSave === true };

    expect({ inDoubt, resolved: resolve.mock.calls.map((c) => c[1]), judged, flushed })
      .toEqual({ inDoubt: true, resolved: ["reload"], judged: { unflushed: true, unsaved: true }, flushed: { unflushed: false, unsaved: false } });
  });
});

describe("a board's record whose read of a refused attach is out as Reload from disk resolves the disk conflict", () => {
  test.each([
    ["of the old path", false],
    ["of the destination its lookup named, as a probe", true],
  ] as const)("a conflicted board's stroke acked, a move on its way heard and the board left for Source, then a refused attach %s, whose read is out as Reload from disk installs the disk's text through the resolve route: the read's 404 leaves the tab with its file and the Reload's file time, stops nothing, and the tab reads saved", async (_case, probe) => {
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(TOOK_DISK);
    const reads: { path: string; gone(): void }[] = [];
    vi.mocked(api.read).mockImplementation((path: string) => new Promise<FileResponse>((_resolve, reject) => {
      reads.push({ path, gone: () => reject(new ApiError(404, `not found: ${path}`)) });
    }));
    vi.spyOn(api, "search").mockResolvedValue([]);
    const tab = installBoard();
    const { sock } = strokeOnTheWire(tab);
    const client = dialOf(sock).client;
    sock.frame({ type: "push-ok", changed: false, version: 1 });
    sock.frame(moved(A, B, client, intent(1), false));
    toSource(tab);
    let refused = greetedFollowDial(nextDial(), A, client);
    if (probe) {
      refused.frame(moved(A, B, client, intent(1), true));
      refused = greetedFollowDial(nextDial(), B, client);
    }
    refused.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
    refused.closeFromServer(1008);
    await vi.advanceTimersByTimeAsync(0);
    expect({ reads: reads.map((r) => r.path), conflicted: readTab(tab.id)?.diskConflicted }, "fixture: the refusal's read is out on a conflicted tab")
      .toEqual({ reads: [probe ? B : A], conflicted: true });
    await reloadFromDisk(tab);
    expect({ resolved: resolve.mock.calls.map((c) => c[1]), token: readTab(tab.id)?.savedMtimeNs }, "fixture: the Reload installed the disk's text")
      .toEqual({ resolved: ["reload"], token: "4000000000" });
    reads[0]!.gone();
    await vi.advanceTimersByTimeAsync(0);

    expect({ token: readTab(tab.id)?.savedMtimeNs, missing: readTab(tab.id)?.fileMissing != null, line: readTab(tab.id)?.saveError ?? null, unsaved: markedUnsaved(tab) })
      .toEqual({ token: "4000000000", missing: false, line: null, unsaved: false });
  });
});

describe("a board stopped for its life when Reload from disk resolves the disk conflict", () => {
  /// A conflicted board's stroke on the wire, its socket lost and the next one refused as unable to verify the board, then the board left for Source: the board's id and the stop's save line.
  function stoppedThenSource(tab: FileTab): { client: string | null; line: string | null | undefined } {
    const { sock } = strokeOnTheWire(tab);
    const client = dialOf(sock).client;
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame({ type: "error", reason: "move-unverified", message: "move-unverified" });
    const line = readTab(tab.id)?.saveError;
    expect(line, "fixture: the board stopped with a save line").toBeTruthy();
    toSource(tab);
    return { client, line };
  }

  test("a stroke on the wire of a conflicted board, its socket lost and the next one refused as unable to verify the board, then Source and Reload from disk answered with the disk's text: back on the canvas a fresh session dials with an id of its own, and no stop line shows", async () => {
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(TOOK_DISK);
    const tab = installBoard();
    const { client } = stoppedThenSource(tab);
    await reloadFromDisk(tab);
    const reloaded = { resolved: resolve.mock.calls.map((c) => c[1]), content: readTab(tab.id)?.content, token: readTab(tab.id)?.savedMtimeNs };
    const dials = sceneSockets.length;
    const { sock } = boardBack(tab);

    expect({ reloaded, dials: sceneSockets.length - dials, ownId: dialOf(sock).client !== client, line: readTab(tab.id)?.saveError ?? null, unsaved: markedUnsaved(tab) })
      .toEqual({ reloaded: { resolved: ["reload"], content: DISK_TEXT, token: "4000000000" }, dials: 1, ownId: true, line: null, unsaved: false });
  });

  test.each([
    ["the resolve route's answer meets no file", "gone"],
    ["the resolve request fails", "failed"],
  ] as const)("a stroke on the wire of a conflicted board, its socket lost and the next one refused as unable to verify the board, then Source and Reload from disk, %s: back on the canvas nothing is dialed and the stop line shows (control)", async (_case, how) => {
    const resolve = vi.spyOn(api, "resolveSessionConflict");
    if (how === "gone") resolve.mockResolvedValue({ ...TOOK_DISK, mtime: null, mtime_ns: null, removed: true } as FileResponse);
    else resolve.mockRejectedValue(new ApiError(500, "the disk could not be read"));
    const tab = installBoard();
    const { line } = stoppedThenSource(tab);
    await reloadFromDisk(tab);
    const resolved = resolve.mock.calls.map((c) => c[1]);
    const dials = sceneSockets.length;
    boardBack(tab);

    expect({ resolved, dials: sceneSockets.length - dials, line: readTab(tab.id)?.saveError, unsaved: markedUnsaved(tab) })
      .toEqual({ resolved: ["reload"], dials: 0, line, unsaved: true });
  });

  test("a stroke on the wire of a conflicted board, its socket lost and the next one refused as unable to verify the board, then Source and Reload from disk, the tab closed and opened again under its id while the resolve request is out: the answer installs nothing in the reopened tab, which keeps its own text, file time and save line (control)", async () => {
    let answer!: (response: FileResponse) => void;
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => new Promise<FileResponse>((go) => { answer = go; }));
    const tab = installBoard();
    const life = tab.tabLifetimeId;
    stoppedThenSource(tab);
    const reloading = forceReloadFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    resolveConfirm(true);
    await vi.advanceTimersByTimeAsync(0);
    expect(resolve.mock.calls.map((c) => c[1]), "fixture: the Reload's resolve request is out").toEqual(["reload"]);
    await closeTab(PANE, tab.id, { force: true });
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== life, loading: reopened.loading }, "fixture: the reopened tab is another life, done loading")
      .toEqual({ newLife: true, loading: false });
    const own = { content: reopened.content, token: reopened.savedMtimeNs, line: reopened.saveError ?? null };
    answer({ ...TOOK_DISK, content: BLUE_TEXT });
    await reloading;
    await vi.advanceTimersByTimeAsync(0);

    expect({ content: readTab(tab.id)?.content, token: readTab(tab.id)?.savedMtimeNs, line: readTab(tab.id)?.saveError ?? null })
      .toEqual(own);
  });
});

/// Whether the save line of `tab`, as the layout holds it, says a classic save failed.
const saysSaveFailed = (tab: FileTab) => readTab(tab.id)?.saveError?.startsWith("the save request failed (") === true;

/// Whether `tab`, as the layout holds it, is marked unsaved.
const markedUnsaved = (tab: FileTab) => readTab(tab.id)?.unresolvedLiveSave === true;

/// A flush that says the session's scene is written.
const CLEAN_FLUSH = { type: "flush", dirty: false, mtime_ns: "4000000000" };

describe("a drawing's save line once the text a session took and could not write is flushed", () => {
  test("red picked on the board's lookup after a move on its way, blue typed in Source and its Cmd+S held, then the record's lookup and probe prove the move and the text written there is taken by a session that cannot write the file, naming the version it holds: back on the canvas, the new session's clean flush ends the tab's unsaved mark and the save line no longer says the save failed", async () => {
    const route = filesRoute(UNFLUSHED);
    const tab = installBoard();
    const { client, lookup } = await redOnLookupThenSource(tab);
    proveOnRecord(lookup, client, "done");
    await vi.advanceTimersByTimeAsync(1_000);
    const { sock } = backOnCanvas(tab, BLUE, true);
    expect({ writes: route.puts.length, failed: saysSaveFailed(tab), unsaved: markedUnsaved(tab) }, "fixture: the write failed and the tab is unsaved")
      .toEqual({ writes: 1, failed: true, unsaved: true });
    sock.frame(CLEAN_FLUSH);

    expect({ unsaved: markedUnsaved(tab), failed: saysSaveFailed(tab) }).toEqual({ unsaved: false, failed: false });
  });

  test("red picked while the board's socket is down, Source at once with blue typed and its Cmd+S taken by a session that cannot write the file, naming the version it holds, back on the canvas 100 ms after the switch: the new session's clean flush ends the tab's unsaved mark and the save line no longer says the save failed", async () => {
    const route = filesRoute(UNFLUSHED);
    const tab = installBoard();
    redWhileDownThenSource(tab);
    await cmdS(tab);
    await vi.advanceTimersByTimeAsync(100);
    const { sock } = backOnCanvas(tab, BLUE, true);
    expect({ writes: route.puts.length, failed: saysSaveFailed(tab), unsaved: markedUnsaved(tab) }, "fixture: the write failed and the tab is unsaved")
      .toEqual({ writes: 1, failed: true, unsaved: true });
    sock.frame(CLEAN_FLUSH);

    expect({ unsaved: markedUnsaved(tab), failed: saysSaveFailed(tab) }).toEqual({ unsaved: false, failed: false });
  });

  test("a live board left for Source at once with blue typed and its Cmd+S taken by a session that cannot write the file, naming the version it holds, then green typed and its Cmd+S answered with a 503 naming no version, and the Source text put back to the saved text, back on the canvas 100 ms after the switch: the new session's clean flush ends the tab's unsaved mark, and the second save's failure stays on the save line (control)", async () => {
    const first = filesRoute(UNFLUSHED);
    const tab = installBoard();
    liveBoard(tab);
    toSource(tab);
    typeBlue(tab);
    await cmdS(tab);
    const firstLine = readTab(tab.id)?.saveError;
    const second = filesRoute(UNFLUSHED_NO_VERSION);
    expect(setTabContentByPerson(readTab(tab.id)!, drawing(GREEN))).toBe("applied");
    await cmdS(tab);
    const secondLine = readTab(tab.id)?.saveError;
    expect({ writes: [first.puts.length, second.puts.length], failed: saysSaveFailed(tab), sameWords: secondLine === firstLine, saved: readTab(tab.id)?.saved }, "fixture: both writes went out, the second failed in the first's words, and the first's text is the saved text")
      .toEqual({ writes: [1, 1], failed: true, sameWords: true, saved: BLUE_TEXT });
    expect(setTabContentByPerson(readTab(tab.id)!, readTab(tab.id)!.saved)).toBe("applied");
    await vi.advanceTimersByTimeAsync(100);
    const { sock } = backOnCanvas(tab, BLUE, true);
    sock.frame(CLEAN_FLUSH);

    expect({ unsaved: markedUnsaved(tab), line: readTab(tab.id)?.saveError }).toEqual({ unsaved: false, line: secondLine });
  });

  test("a live board left for Source at once with blue typed and its Cmd+S taken by a session that cannot write the file, naming the version it holds, back on the canvas 100 ms after the switch, then a move on its way and a Cmd+S the follow holds: the clean flush on the follow's lookup ends the tab's unsaved mark, and the save line keeps the follow's line (control)", async () => {
    const route = filesRoute(UNFLUSHED);
    const tab = installBoard();
    liveBoard(tab);
    toSource(tab);
    typeBlue(tab);
    await cmdS(tab);
    const failedLine = readTab(tab.id)?.saveError;
    const failed = saysSaveFailed(tab);
    await vi.advanceTimersByTimeAsync(100);
    const { sock } = backOnCanvas(tab, BLUE, true);
    const client = dialOf(sock).client;
    sock.frame(moved(A, B, client, intent(1), false));
    const lookup = greetedFollowDial(nextDial(), A, client);
    await cmdS(tab);
    const holdLine = readTab(tab.id)?.saveError;
    expect({ writes: route.puts.length, failed, clean: readTab(tab.id)?.content === readTab(tab.id)?.saved, held: holdLine != null && holdLine !== failedLine, unsaved: markedUnsaved(tab) }, "fixture: the first write failed, the text is clean, the follow held the second Cmd+S with a line of its own, and the tab is unsaved")
      .toEqual({ writes: 1, failed: true, clean: true, held: true, unsaved: true });
    lookup.frame(CLEAN_FLUSH);

    expect({ unsaved: markedUnsaved(tab), line: readTab(tab.id)?.saveError }).toEqual({ unsaved: false, line: holdLine });
  });
});

describe("a board's socket kept for its push's answer as it leaves for Source", () => {
  /// A live board, red picked on it and that push acked as changing the scene and not yet written; its socket lost and the next one dialed and opened, greeted before the board leaves where `greeted` and then sent `early`'s frame where given; then the board leaves for Source at once, with that socket kept for the push's flush: the kept socket, the board's id, the tab's file time as the board left, and the count of sockets dialed by then.
  function keptForFlush(tab: FileTab, greeted: boolean, early?: (sock: FakeSceneSocket) => Record<string, unknown>) {
    const { canvas, sock, client } = liveBoard(tab);
    pick(canvas, RED);
    sock.frame({ type: "push-ok", changed: true, version: 2 });
    sock.closeFromServer(1006);
    const kept = nextDial();
    kept.open();
    if (greeted) kept.hello();
    if (early !== undefined) kept.frame(early(kept));
    const token = readTab(tab.id)?.savedMtimeNs;
    toSource(tab);
    expect(kept.closedByClient, "fixture: the socket stays for the push's flush").toBe(false);
    return { kept, client, token, dials: sceneSockets.length };
  }

  /// The server's refusal of the board's id for `reason`.
  const refusal = (reason: string) => () => ({ type: "error", reason, message: reason });

  /// A first snapshot on `sock` that echoes the board's id at `path`.
  const echoAt = (path: string) => (sock: FakeSceneSocket) => ({ ...echoedSnapshot(sock, []), path });

  test.each([
    ["refused as unable to verify the board", refusal("move-unverified")],
    ["refused as its id in use", refusal("client-id-in-use")],
    ["answered by a first snapshot that echoes the board's id at another path", echoAt(B)],
  ] as const)("the kept socket greeted after the board left, %s, then closed: a Cmd+S of text typed in Source writes nothing, and the tab reads unsaved with a save line", async (_case, answer) => {
    const route = filesRoute(WRITTEN);
    const tab = installBoard();
    const { kept } = keptForFlush(tab, false);
    kept.hello();
    kept.frame(answer(kept));
    kept.closeFromServer(1008);
    typeBlue(tab);
    await cmdS(tab);

    expect({ puts: route.puts.map((put) => put.path), unsaved: markedUnsaved(tab), line: readTab(tab.id)?.saveError != null })
      .toEqual({ puts: [], unsaved: true, line: true });
  });

  test.each([
    ["its id refused", refusal("client-id-in-use")],
    ["a first snapshot that echoes the board's id at another path", echoAt(B)],
  ] as const)("the kept socket greeted before the board left, then %s on it after it left: the board stops, the tab reads unsaved with a save line and keeps its file time, and nothing is dialed", async (_case, answer) => {
    const tab = installBoard();
    const { kept, token, dials } = keptForFlush(tab, true);
    kept.frame(answer(kept));
    vi.advanceTimersByTime(2_000);

    expect({ dials: sceneSockets.length - dials, token: readTab(tab.id)?.savedMtimeNs, unsaved: markedUnsaved(tab), line: readTab(tab.id)?.saveError != null })
      .toEqual({ dials: 0, token, unsaved: true, line: true });
  });

  test("the kept socket greeted before the board left, the board back on its canvas, then its id refused on the kept socket: the new session's socket stays, and the tab has no save line and is not marked unsaved (control)", () => {
    const tab = installBoard();
    const { kept } = keptForFlush(tab, true);
    const back = boardBack(tab);
    expect(back.sock, "fixture: the board's new session dialed a socket of its own").not.toBe(kept);
    kept.frame(refusal("client-id-in-use")());
    vi.advanceTimersByTime(2_000);

    expect({ closed: back.sock.closedByClient, line: readTab(tab.id)?.saveError ?? null, unsaved: markedUnsaved(tab) })
      .toEqual({ closed: false, line: null, unsaved: false });
  });

  test.each([
    ["with no file time", null],
    ["with a file time", "9876543210"],
  ] as const)("the kept socket greeted before the board left, then a first snapshot that echoes the board %s after it left, and a move on its way: the board's record looks the old path up with the same id and resume=1, no save line shows, and the tab keeps its file time", (_case, mtimeNs) => {
    const tab = installBoard();
    const { kept, client, token, dials } = keptForFlush(tab, true);
    kept.frame(echoedSnapshot(kept, [], { mtime_ns: mtimeNs }));
    kept.frame(moved(A, B, client, intent(2), false));
    vi.advanceTimersByTime(2_000);

    expect({ dials: sceneSockets.slice(dials).map(dialOf), token: readTab(tab.id)?.savedMtimeNs, line: readTab(tab.id)?.saveError ?? null })
      .toEqual({ dials: [followDial(A, client)], token, line: null });
  });

  test("the kept socket greeted before the board left, then a first snapshot that echoes the board after it left, a later snapshot at the path dialed that names no id, as a resolution in any window sends every socket of the file, and a move on its way: the board's record looks the old path up with the same id and resume=1, no save line shows, the tab keeps its file time, and the board is not stopped", () => {
    const tab = installBoard();
    const { kept, client, token, dials } = keptForFlush(tab, true);
    kept.frame(echoedSnapshot(kept, []));
    kept.frame(sceneSnapshot([], { path: A }));
    kept.frame(moved(A, B, client, intent(2), false));
    vi.advanceTimersByTime(2_000);

    expect({ dials: sceneSockets.slice(dials).map(dialOf), token: readTab(tab.id)?.savedMtimeNs, line: readTab(tab.id)?.saveError ?? null, unsaved: markedUnsaved(tab) })
      .toEqual({ dials: [followDial(A, client)], token, line: null, unsaved: false });
  });

  test("the kept socket greeted and its echoed first snapshot with no file time in before the board left, then a move on its way after it left: the board's record looks the old path up with the same id and resume=1, no save line shows, and the tab keeps its file time (control)", () => {
    const tab = installBoard();
    const { kept, client, token, dials } = keptForFlush(tab, true, (sock) => echoedSnapshot(sock, [], { mtime_ns: null }));
    kept.frame(moved(A, B, client, intent(2), false));
    vi.advanceTimersByTime(2_000);

    expect({ dials: sceneSockets.slice(dials).map(dialOf), token: readTab(tab.id)?.savedMtimeNs, line: readTab(tab.id)?.saveError ?? null })
      .toEqual({ dials: [followDial(A, client)], token, line: null });
  });

  test("the kept socket greeted before the board left, then a move on its way after it left before any snapshot: the board stops, the tab reads unsaved with a save line and keeps its file time, and nothing is dialed (control)", () => {
    const tab = installBoard();
    const { kept, client, token, dials } = keptForFlush(tab, true);
    kept.frame(moved(A, B, client, intent(2), false));
    vi.advanceTimersByTime(2_000);

    expect({ dials: sceneSockets.length - dials, token: readTab(tab.id)?.savedMtimeNs, unsaved: markedUnsaved(tab), line: readTab(tab.id)?.saveError != null })
      .toEqual({ dials: 0, token, unsaved: true, line: true });
  });

  test.each([
    ["the kept socket closed before the board came back (control)", "before", false],
    ["the kept socket refused as its id in use and closed before the board came back (control)", "before", true],
    ["then the kept socket closed", "after", false],
    ["then the kept socket refused as its id in use and closed", "after", true],
    ["then no answer on the kept socket until its wait runs out", "never", false],
  ] as const)("the board back on its canvas, which takes the tab from the kept socket's wait, and left again for Source before its new socket answers, blue typed there and the board back on its canvas, where it takes no session, %s: the autosave writes the text typed once, the save is not held and has no line, and the board takes a session again", async (_case, when, refused) => {
    const route = filesRoute(WRITTEN);
    const tab = installBoard();
    const { kept } = keptForFlush(tab, true);
    const back = boardBack(tab);
    expect(back.sock, "fixture: the board's new session dialed a socket of its own").not.toBe(kept);
    toSource(tab);
    typeBlue(tab);
    const answer = () => {
      if (refused) kept.frame(refusal("client-id-in-use")());
      kept.closeFromServer(1006);
    };
    if (when === "before") answer();
    readTab(tab.id)!.mode = "canvas";
    sceneBoardBack(readTab(tab.id)!);
    expect(acquireSceneSession(readTab(tab.id)!), "fixture: the board takes no session before the text typed is written").toBeNull();
    if (when === "after") answer();
    await vi.advanceTimersByTimeAsync(6_000);
    const auto = route.puts.length;
    if (auto === 0) await cmdS(tab);
    const takes = acquireSceneSession(readTab(tab.id)!) !== null;

    expect({ auto, puts: route.puts, takes, held: readTab(tab.id)?.unresolvedLivePush === true, line: readTab(tab.id)?.saveError ?? null })
      .toEqual({ auto: 1, puts: [{ path: A, text: BLUE_TEXT }], takes: true, held: false, line: null });
  });

  test("blue typed in Source and the board back on its canvas while the kept socket still waits for its push's flush: nothing is written, then the flush comes and the text typed is written once, naming the file time the flush gave (control)", async () => {
    const route = filesRoute(WRITTEN);
    const tab = installBoard();
    const { kept } = keptForFlush(tab, true);
    typeBlue(tab);
    readTab(tab.id)!.mode = "canvas";
    sceneBoardBack(readTab(tab.id)!);
    expect(acquireSceneSession(readTab(tab.id)!), "fixture: the board takes no session before the text typed is written").toBeNull();
    await vi.advanceTimersByTimeAsync(2_000);
    const whileWaiting = route.puts.length;
    kept.frame({ type: "flush", dirty: false, mtime_ns: "4000000000" });
    await vi.advanceTimersByTimeAsync(2_000);

    expect({ whileWaiting, puts: route.puts, tokens: route.tokens })
      .toEqual({ whileWaiting: 0, puts: [{ path: A, text: BLUE_TEXT }], tokens: ["4000000000"] });
  });

  test("the kept socket greeted after the board left: past the bound on its snapshot the Source tab shows no session", async () => {
    const tab = installBoard();
    const { kept } = keptForFlush(tab, false);
    kept.hello();
    await vi.advanceTimersByTimeAsync(SCENE_SNAPSHOT_TIMEOUT_MS + 1_000);

    expect({ state: readTab(tab.id)?.doc?.state ?? null }).toEqual({ state: null });
  });
});
