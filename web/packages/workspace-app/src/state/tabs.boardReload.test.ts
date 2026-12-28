// @vitest-environment jsdom
//
// A board's claims once the person's Reload in Source replaces the tab's text with the file's. The person picks a background on the board while its socket is down and goes to Source at once, where the text names another background. A load that installs the file's text, whichever way the person asked for it (Reload after a write refused as the conflict, the same Reload where no session holds the path, or Reload from disk), gives up every claim the board held for that life of the tab: back on its canvas, at once or long after, the board offers none of them and is handed the file's background. A load that installs nothing, and a refused write left unanswered, give up nothing, and a later life of the tab under the same id keeps its own claims whatever a load of the closed life does. A check of the board's file that a refused attach began before Reload from disk resolved the disk conflict says nothing of the text that Reload installed: a 404 it hears after leaves the tab with its file, and its wait to ask again, armed before the Reload, sends no read once it passes, so the tab holds no text unchecked. A board stopped for its tab's life and then closed reopens without the stop's line, which told the person to reopen it, through its new session's attach and the flush of a stroke; a line that still says something true of the reopened tab, a push left in doubt or a file a Reload found gone, stays, and a stop of the new life shows its line again. A stopped board closed with its session left to the release's linger and reopened inside it takes a session of its own and goes live, and the closed life's session ends without writing its push in doubt, its marks or its close protection into the reopened tab, while a board moved to another pane inside the linger keeps its session. A live board closed the same way and reopened inside the linger with no canvas taking a session takes nothing from the closed life's session: its wait for a push's answer protects, stamps and holds nothing of the reopened tab, and its flush, its word that the file was removed and its refused attach leave the reopened tab's marks, file and tokens as they are, so the reopened board's own session that later says its write is in the file ends its unsaved mark and that write's save line together, while a board that leaves for Source with no close still waits for its push's answer. A reopened board whose canvas asks for a session it cannot take yet, its text past the size a session takes or a save of it out, lets the closed life's session go at once all the same. While it lingers, the closed life's session answers nothing for a reopened tab that takes none: a close of that tab protects at once only what it protects past the linger, its Cmd+S writes though that session's socket is down past the reconnect grace, and it does not read as holding a change its file lacks, while a board moved to another pane inside the linger keeps its session's protection and its hold on the save. Nor does the closed life's first snapshot, heard late, answer the watcher's word that the file was removed for the reopened tab: that tab's check reads the file and marks the tab missing, while a board's own first snapshot still answers the word it kept while it connected. A word the watcher said while the closed board was attached passes, as that board's session ends, to the check of the tab reopened under the id inside the linger, which reads the file, and is dropped when no tab holds the id by then, so a tab reopened after the linger holds no text unchecked. A peer window that joins the closed board on its socket inside the linger keeps that word for the tab reopened after it, and begins the check of a tab reopened before it at the join; that check reads the file once the missing-file check's debounce has passed, so the read lands inside the linger only when the join comes more than that debounce before the linger ends. A board closed while a save of its closed tab's text is out and reopened keeps its own unflushed write's save line for its own flush to take off, whatever that closed save meets. A board whose save line said its file is moving, and that was then closed, reopens without that line through its new session's attach and the flush of a stroke, and a line saying its file is gone stays.
//
// Each write goes through the real files client, with fetch answered by hand. Run as a peer window, on fake time.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setFetchImpl } from "../api/transport";
import type { FileResponse } from "../api/types";
import {
  bindFakeCanvas,
  boardTab,
  echoedSnapshot,
  installSceneSockets,
  lastSceneSocket,
  removeSceneSockets,
  SCENE_BUFFER,
  SCENE_MTIME,
  sceneElement,
  sceneSockets,
  type FakeCanvas,
  type FakeSceneSocket,
} from "../__tests__/sceneSockets";
import { readTab, resetLayout } from "../__tests__/tabs";
import { riskReasons } from "./closeState.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import {
  acquireSceneSession,
  releaseSceneSession,
  resetSceneSyncForTests,
  sceneBoardBack,
  sceneBoardLeft,
  sceneSessionFor,
  type SceneSession,
  type WireAppState,
} from "./sceneSync.svelte";
import {
  closePane,
  closeTab,
  closeTabsInPane,
  confirmPaneClose,
  conflictDialog,
  forceReloadFromDisk,
  forgetFileChecksForTests,
  holdsUncheckedFileText,
  isDocSavePaused,
  isDocUnflushed,
  moveTab,
  reloadConflictedTab,
  reopenClosedTab,
  saveTabByPerson,
  scheduleAutosave,
  scheduleMissingFileCheck,
  sessionRetakes,
  setTabContentByPerson,
  splitPane,
  UNRESOLVED_LIVE_PUSH_REASON,
  type FileTab,
} from "./tabs.svelte";

const PANE = "pane-board-reload";
const A = "boards/a.excalidraw";

const WHITE = { viewBackgroundColor: "#ffffff" };
const RED = { viewBackgroundColor: "#ff0000" };
const BLUE = { viewBackgroundColor: "#0000ff" };
const GRID = { gridModeEnabled: true };

/// A drawing's text whose appState is `appState`, with an element where `element` names one.
const drawing = (appState: WireAppState, element?: string) =>
  JSON.stringify({ type: "excalidraw", version: 2, source: "test", elements: element === undefined ? [] : [sceneElement(element)], appState, files: {} });

/// The text typed in Source: the background named blue.
const TYPED = drawing(BLUE);

/// The file's text a Reload reads: the background named blue, beside an element the file holds.
const ON_DISK = drawing(BLUE, "on-disk");

/// How the files route answers a write: its status and body.
type WriteAnswer = { status: number; body: unknown };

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
  vi.spyOn(api, "read").mockImplementation(async (path: string) => ({ path, content: ON_DISK, mtime: 3, mtime_ns: "3000000000" }) as FileResponse);
});

afterEach(() => {
  if (confirmState.open) resolveConfirm(false);
  resetSceneSyncForTests();
  removeSceneSockets();
  setFetchImpl(null);
  resetLayout([]);
  vi.restoreAllMocks();
  vi.useRealTimers();
  localStorage.clear();
});

/// The files route as fetch reaches it: each write handed to fetch answered with `answer`; the paths written. Any other request is answered empty.
function filesRoute(answer: WriteAnswer): string[] {
  const puts: string[] = [];
  setFetchImpl(async (input, init) => {
    if (init?.method !== "PUT") return new Response("{}", { status: 200 });
    const url = new URL(input, "http://page.test");
    puts.push(decodeURIComponent(url.pathname.slice(url.pathname.indexOf("/api/fs/") + "/api/fs/".length)));
    return new Response(JSON.stringify(answer.body), { status: answer.status, headers: { "content-type": "application/json" } });
  });
  return puts;
}

/// Every load's read of the file: answered with the file's text and time, failed with `fails`, or, for the first read alone where `holdsFirst`, held until `release`; the paths read.
function fileReads(how: { fails?: ApiError; holdsFirst?: boolean } = {}): { paths: string[]; release(): void } {
  const paths: string[] = [];
  const waiting: (() => void)[] = [];
  vi.spyOn(api, "readStream").mockImplementation(async (path: string) => {
    paths.push(path);
    if (how.holdsFirst && paths.length === 1) await new Promise<void>((resolve) => waiting.push(resolve));
    if (how.fails !== undefined) throw how.fails;
    return { path, content: ON_DISK, mtime: 3, mtime_ns: "3000000000", writable: true } as Awaited<ReturnType<typeof api.readStream>>;
  });
  return { paths, release: () => { for (const go of waiting.splice(0)) go(); } };
}

/// A board tab at A in the layout, as the layout holds it.
function installBoard(): FileTab {
  const made = boardTab({ path: A });
  resetLayout([made], { id: PANE });
  return readTab(made.id)!;
}

/// A board taken live, its first snapshot echoed with the authority's appState white, then its socket lost.
function boardDown(tab: FileTab): FakeCanvas {
  const session = acquireSceneSession(tab)!;
  const canvas = bindFakeCanvas(session);
  const sock = lastSceneSocket();
  sock.open();
  sock.hello();
  sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
  sock.closeFromServer(1006);
  return canvas;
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

/// A board picks red while its socket is down and leaves for Source at once, where the person types.
function redThenSource(tab: FileTab): void {
  pick(boardDown(tab), RED);
  toSource(tab);
  expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
}

/// A Cmd+S of the tab as the layout holds it, its answer let in.
async function cmdS(tab: FileTab): Promise<void> {
  const saving = saveTabByPerson(readTab(tab.id)!);
  await vi.advanceTimersByTimeAsync(0);
  await saving;
}

/// The board back on its canvas from Source, a session taken and a board bound to it, and that session's first snapshot echoed with the authority's appState `held`: the board, and the socket.
function backOnCanvas(tab: FileTab, held: WireAppState): { canvas: FakeCanvas; sock: FakeSceneSocket } {
  readTab(tab.id)!.mode = "canvas";
  sceneBoardBack(readTab(tab.id)!);
  const session = acquireSceneSession(readTab(tab.id)!);
  expect(session, "fixture: the board takes a session").not.toBeNull();
  const canvas = bindFakeCanvas(session!);
  const sock = lastSceneSocket();
  sock.open();
  sock.hello();
  sock.frame(echoedSnapshot(sock, [], { appState: held }));
  return { canvas, sock };
}

/// The appState of every push sent on any socket.
const pushedAppStates = () => sceneSockets.flatMap((s) => s.frames("push")).map((f) => f.appState);

/// What the board shows once it is back: the tab's text, every push sent on any socket, and the appState the board was last handed.
const endOf = (tab: FileTab, canvas: FakeCanvas) => ({ content: readTab(tab.id)?.content, pushed: pushedAppStates(), handed: canvas.snapshots.at(-1)?.appState });

describe("a board's claims once the person's Reload replaces the text typed in Source", () => {
  test.each([
    ["100 ms", "", 100],
    ["300 ms", " (control)", 300],
  ] as const)("red picked while the board's socket is down, Source at once with text typed and its Cmd+S refused as the conflict, then Reload, which reads the file and installs it; back on the canvas %s after the switch: no push at all, and the board is handed the file's blue%s", async (_case, _control, back) => {
    const puts = filesRoute(conflict(false));
    const reads = fileReads();
    const tab = installBoard();
    redThenSource(tab);
    await cmdS(tab);
    expect({ open: conflictDialog.open, disk: conflictDialog.diskConflicted }, "fixture: the question is over another writer's change").toEqual({ open: true, disk: false });
    await reloadConflictedTab();
    await vi.advanceTimersByTimeAsync(back);
    const { canvas } = backOnCanvas(tab, BLUE);

    expect({ puts, reads: reads.paths, ...endOf(tab, canvas) }).toEqual({ puts: [A], reads: [A], content: ON_DISK, pushed: [], handed: BLUE });
  });

  test("red picked while the board's socket is down, Source at once with text typed and its Cmd+S refused as the conflict over the disk's side, then Reload, which no session holds the path to resolve, reads the file and installs it; back on the canvas 100 ms after the switch: no push at all, and the board is handed the file's blue", async () => {
    filesRoute(conflict(true));
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(404, "no session holds the path"));
    const reads = fileReads();
    const tab = installBoard();
    redThenSource(tab);
    await cmdS(tab);
    expect({ open: conflictDialog.open, disk: conflictDialog.diskConflicted }, "fixture: the question is over the disk's side").toEqual({ open: true, disk: true });
    await reloadConflictedTab();
    await vi.advanceTimersByTimeAsync(100);
    const { canvas } = backOnCanvas(tab, BLUE);

    expect({ resolved: resolve.mock.calls.length, reads: reads.paths, ...endOf(tab, canvas) }).toEqual({ resolved: 1, reads: [A], content: ON_DISK, pushed: [], handed: BLUE });
  });

  test("red picked while the board's socket is down, Source at once with text typed, then Reload from disk, its question answered yes, which reads the file and installs it; back on the canvas 100 ms after the switch: no push at all, and the board is handed the file's blue", async () => {
    const reads = fileReads();
    const tab = installBoard();
    redThenSource(tab);
    const reloading = forceReloadFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    const asked = confirmState.open;
    resolveConfirm(true);
    await reloading;
    await vi.advanceTimersByTimeAsync(100);
    const { canvas } = backOnCanvas(tab, BLUE);

    expect({ asked, reads: reads.paths, ...endOf(tab, canvas) }).toEqual({ asked: true, reads: [A], content: ON_DISK, pushed: [], handed: BLUE });
  });
});

describe("a board's claims under a tab closed and reopened while a Reload of its closed life reads", () => {
  test("red picked, Source with text typed, its Cmd+S refused as the conflict and Reload's read held; the tab closed and reopened under its id, its board taking the grid while down and leaving for Source; the held read then answers: back on the canvas the reopened tab offers the grid alone, with no red", async () => {
    filesRoute(conflict(false));
    const reads = fileReads({ holdsFirst: true });
    const tab = installBoard();
    const life = tab.tabLifetimeId;
    redThenSource(tab);
    await cmdS(tab);
    const reloading = reloadConflictedTab();
    await vi.advanceTimersByTimeAsync(0);
    expect(reads.paths, "fixture: the Reload's read is out").toEqual([A]);
    await closeTab(PANE, tab.id, { force: true });
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== life, loading: reopened.loading }, "fixture: the reopened tab is another life, done loading").toEqual({ newLife: true, loading: false });
    pick(boardDown(reopened), GRID);
    toSource(reopened);
    reads.release();
    await reloading;
    await vi.advanceTimersByTimeAsync(0);
    const { sock } = backOnCanvas(reopened, WHITE);

    expect({ offered: sock.frames("push").map((f) => f.appState), pushed: pushedAppStates() })
      .toEqual({ offered: [{ ...WHITE, ...GRID }], pushed: [{ ...WHITE, ...GRID }] });
  });
});

describe("a board's claims when a chosen Reload installs inside its session's release linger", () => {
  /// Reload from disk of the tab, its question answered yes, which no session holds the path to resolve: the load reads the file and installs it while the session let go with the linger is still registered. What was asked and resolved, and whether that session still lingered at the install.
  async function reloadInsideLinger(tab: FileTab, resolve: { mock: { calls: unknown[] } }) {
    const lingering = sceneSessionFor(tab.id);
    expect(lingering, "fixture: a session lingers").toBeDefined();
    const reloading = forceReloadFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    const asked = confirmState.open;
    resolveConfirm(true);
    await reloading;
    expect({ asked, resolved: resolve.mock.calls.length, lingered: sceneSessionFor(tab.id) === lingering, content: readTab(tab.id)?.content },
      "fixture: asked, the resolve route answers no session, and the file installs while the session lingers")
      .toEqual({ asked: true, resolved: 1, lingered: true, content: ON_DISK });
  }

  /// The pushes sent on any socket that carry the person's stroke.
  const strokePushes = () => sceneSockets.flatMap((s) => s.frames("push"))
    .filter((f) => (f.elements as { id: string }[]).some((el) => el.id === "stroke")).length;

  test("red picked while the board's socket is down, its canvas let go with the linger, then Reload from disk inside the linger: back on the canvas past the linger, no push at all, and the board is handed the file's blue", async () => {
    const reads = fileReads();
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(404, "no session holds the path"));
    const tab = installBoard();
    pick(boardDown(tab), RED);
    releaseSceneSession(tab.id);
    await reloadInsideLinger(tab, resolve);
    await vi.advanceTimersByTimeAsync(300);
    const { canvas } = backOnCanvas(tab, BLUE);

    expect({ reads: reads.paths, ...endOf(tab, canvas) }).toEqual({ reads: [A], content: ON_DISK, pushed: [], handed: BLUE });
  });

  test("a stroke's push on the wire with no answer, the canvas unbound and let go with the linger, then Reload from disk inside the linger: back on the canvas past the linger, the stroke is neither handed to the board nor pushed again", async () => {
    fileReads();
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(404, "no session holds the path"));
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    expect({ inFlight: session.closeReading().pushInFlight, strokePushes: strokePushes() }, "fixture: the stroke's push is on the wire").toEqual({ inFlight: true, strokePushes: 1 });
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    await reloadInsideLinger(tab, resolve);
    await vi.advanceTimersByTimeAsync(300);
    const { canvas: back } = backOnCanvas(tab, BLUE);

    expect({ strokePushes: strokePushes(), handed: back.snapshots.flatMap((s) => s.elements.map((el) => el.id)), pending: back.pending.map((el) => el.id) })
      .toEqual({ strokePushes: 1, handed: [], pending: [] });
  });

  test("red picked, Source with text typed, its Cmd+S refused as the conflict and Reload's read held; the tab closed and reopened under its id, its board taking the grid while down and its canvas let go with the linger; the held read then answers inside it: the closed tab's Reload installs nothing, and the reopened tab's lingering session keeps its grid, which back on the canvas past the linger is offered alone, with no red (control)", async () => {
    filesRoute(conflict(false));
    const reads = fileReads({ holdsFirst: true });
    const tab = installBoard();
    const life = tab.tabLifetimeId;
    redThenSource(tab);
    await cmdS(tab);
    const reloading = reloadConflictedTab();
    await vi.advanceTimersByTimeAsync(0);
    expect(reads.paths, "fixture: the Reload's read is out").toEqual([A]);
    await closeTab(PANE, tab.id, { force: true });
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== life, loading: reopened.loading }, "fixture: the reopened tab is another life, done loading").toEqual({ newLife: true, loading: false });
    pick(boardDown(reopened), GRID);
    releaseSceneSession(reopened.id);
    const lingering = sceneSessionFor(reopened.id);
    reads.release();
    await reloading;
    await vi.advanceTimersByTimeAsync(0);
    expect(lingering !== undefined && sceneSessionFor(reopened.id) === lingering, "fixture: the reopened tab's session lingers as the read answers").toBe(true);
    await vi.advanceTimersByTimeAsync(300);
    const { sock } = backOnCanvas(reopened, WHITE);

    expect({ offered: sock.frames("push").map((f) => f.appState), pushed: pushedAppStates() })
      .toEqual({ offered: [{ ...WHITE, ...GRID }], pushed: [{ ...WHITE, ...GRID }] });
  });
});

describe("a board stopped for its life when a chosen Reload installs inside its session's release linger", () => {
  /// The resolve route's answer to a Reload that takes the disk's scene, naming the version the session holds it at.
  const TOOK_DISK = { path: A, content: ON_DISK, mtime: 4, mtime_ns: "4000000000", authority_version: 4, writable: true } as FileResponse;

  /// Move time on until a socket is dialed after the ones there are now, and hand it back.
  function nextDial(): FakeSceneSocket {
    const dials = sceneSockets.length;
    for (let waited = 0; sceneSockets.length === dials && waited < 30_000; waited += 50) vi.advanceTimersByTime(50);
    expect(sceneSockets.length).toBe(dials + 1);
    return lastSceneSocket();
  }

  /// What the board's lost socket leaves of a stroke: none drawn, its push on the wire with no answer, or its push acked as changing the scene and not yet written.
  type Stroke = "none" | "in doubt" | "acked unwritten";

  /// A board taken live, its first snapshot echoed (holding a disk conflict where `conflicted`), a stroke drawn where `stroke` says, its socket lost and the next one refused as unable to verify the board: the stopped session, its board and its id.
  function stoppedBoard(tab: FileTab, conflicted: boolean, stroke: Stroke = "none"): { session: SceneSession; canvas: FakeCanvas; client: string | null } {
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE, conflicted }));
    if (stroke !== "none") {
      canvas.pending = [sceneElement("stroke")];
      canvas.flushPendingLocal();
      expect(session.closeReading().pushInFlight, "fixture: the stroke's push is on the wire").toBe(true);
    }
    if (stroke === "acked unwritten") {
      sock.frame({ type: "push-ok", changed: true, version: 2 });
      expect(session.closeReading().ownPushUnflushed, "fixture: the stroke's push is acked and not yet written").toBe(true);
    }
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame({ type: "error", reason: "move-unverified", message: "move-unverified" });
    expect({ line: readTab(tab.id)?.saveError != null, unsaved: readTab(tab.id)?.unresolvedLiveSave }, "fixture: the board stopped").toEqual({ line: true, unsaved: true });
    return { session, canvas, client: sock.query().get("client") };
  }

  /// Reload from disk of the tab, its question answered yes.
  async function reloadFromDisk(tab: FileTab): Promise<void> {
    const reloading = forceReloadFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    expect(confirmState.open, "fixture: Reload from disk asks first").toBe(true);
    resolveConfirm(true);
    await reloading;
  }

  /// The Reload's way to the file: the resolve route answering with the disk's text over a conflicted board, or, with no session there to resolve it, a load whose read answers or fails.
  type Route = "resolve" | "load" | "failed load";

  /// Set the files and resolve routes up for `route`: the reads of the file.
  function routeFor(route: Route): { paths: string[] } {
    if (route === "resolve") vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(TOOK_DISK);
    else vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(404, "no session holds the path"));
    return fileReads(route === "failed load" ? { fails: new ApiError(500, "the read failed") } : {});
  }

  /// A board stopped as unable to verify it, its canvas let go with the linger, then Reload from disk inside it by `route`, then the canvas remounted `ms` later: whether the remount took another session, the sockets dialed from the Reload on, whether the last dialed with an id other than the stopped one, the tab's text, and the reads of the file.
  async function remountAfter(route: Route, ms: number) {
    const reads = routeFor(route);
    const tab = installBoard();
    const { session, canvas, client } = stoppedBoard(tab, route === "resolve");
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    const dials = sceneSockets.length;
    await reloadFromDisk(tab);
    vi.advanceTimersByTime(ms);
    const live = acquireSceneSession(readTab(tab.id)!)!;
    bindFakeCanvas(live);
    vi.advanceTimersByTime(5_000);
    return {
      another: live !== session,
      dials: sceneSockets.length - dials,
      ownId: lastSceneSocket().query().get("client") !== client,
      content: readTab(tab.id)?.content,
      reads: reads.paths,
    };
  }

  test.each([
    ["read by a load", "load", [A]],
    ["resolved through the resolve route with the disk's text", "resolve", []],
  ] as const)("a board stopped as unable to verify the board, its canvas let go with the linger, then Reload from disk %s inside it: a remount at once takes a fresh session that dials with an id of its own", async (_case, route, reads) => {
    expect(await remountAfter(route, 0)).toEqual({ another: true, dials: 1, ownId: true, content: ON_DISK, reads });
  });

  test("a board stopped as unable to verify the board, its canvas let go with the linger, then Reload from disk read by a load inside it: a remount past the linger takes a fresh session that dials with an id of its own (control)", async () => {
    expect(await remountAfter("load", 300)).toEqual({ another: true, dials: 1, ownId: true, content: ON_DISK, reads: [A] });
  });

  test("a board stopped as unable to verify the board, its canvas let go with the linger, then Reload from disk inside it, whose read fails: a remount at once takes the same session back and nothing is dialed (control)", async () => {
    expect(await remountAfter("failed load", 0)).toEqual({ another: false, dials: 0, ownId: false, content: SCENE_BUFFER, reads: [A] });
  });

  test.each([
    ["resolved through the resolve route with the disk's text", "resolve", []],
    ["read by a load", "load", [A]],
  ] as const)("a board stopped as unable to verify the board and still on its canvas, then Reload from disk %s: its stopped session goes at once, and the session its canvas takes then dials with an id of its own", async (_case, route, reads) => {
    const files = routeFor(route);
    const tab = installBoard();
    const { session, client } = stoppedBoard(tab, route === "resolve");
    const dials = sceneSockets.length;
    await reloadFromDisk(tab);
    const kept = sceneSessionFor(tab.id) === session;
    bindFakeCanvas(acquireSceneSession(readTab(tab.id)!)!);
    vi.advanceTimersByTime(5_000);

    expect({ kept, dials: sceneSockets.length - dials, ownId: lastSceneSocket().query().get("client") !== client, content: readTab(tab.id)?.content, reads: files.paths })
      .toEqual({ kept: false, dials: 1, ownId: true, content: ON_DISK, reads });
  });

  /// A board stopped as unable to verify it and still on its canvas, then Reload from disk by `route`, then the canvas let go with the linger and remounted `ms` later: whether the remount took another session, the sockets dialed from the Reload on, whether the last dialed with an id other than the stopped one, the tab's text, and the reads of the file.
  async function remountAfterReloadOnCanvas(route: Route, ms: number) {
    const reads = routeFor(route);
    const tab = installBoard();
    const { session, canvas, client } = stoppedBoard(tab, route === "resolve");
    const dials = sceneSockets.length;
    await reloadFromDisk(tab);
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    vi.advanceTimersByTime(ms);
    const live = acquireSceneSession(readTab(tab.id)!)!;
    bindFakeCanvas(live);
    vi.advanceTimersByTime(5_000);
    return {
      another: live !== session,
      dials: sceneSockets.length - dials,
      ownId: lastSceneSocket().query().get("client") !== client,
      content: readTab(tab.id)?.content,
      reads: reads.paths,
    };
  }

  test.each([
    ["resolved through the resolve route with the disk's text", "resolve", []],
    ["read by a load", "load", [A]],
  ] as const)("a board stopped as unable to verify the board and still on its canvas, then Reload from disk %s, then its canvas let go with the linger: a remount at once takes a fresh session that dials with an id of its own", async (_case, route, reads) => {
    expect(await remountAfterReloadOnCanvas(route, 0)).toEqual({ another: true, dials: 1, ownId: true, content: ON_DISK, reads });
  });

  test.each([
    ["resolved through the resolve route with the disk's text", "resolve", []],
    ["read by a load", "load", [A]],
  ] as const)("a board stopped as unable to verify the board and still on its canvas, then Reload from disk %s, then its canvas let go with the linger: a remount past the linger takes a fresh session that dials with an id of its own (control)", async (_case, route, reads) => {
    expect(await remountAfterReloadOnCanvas(route, 300)).toEqual({ another: true, dials: 1, ownId: true, content: ON_DISK, reads });
  });

  test("a conflicted board stopped as unable to verify the board and still on its canvas, then Reload from disk whose resolve answer meets no file: the canvas keeps its stopped session, its host is not asked to take another and nothing is dialed, and the tab is missing its file and reads unsaved with the line the Reload left in place of the stop's (control)", async () => {
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({ ...TOOK_DISK, mtime: null, mtime_ns: null, removed: true } as FileResponse);
    const reads = fileReads();
    const tab = installBoard();
    const { session } = stoppedBoard(tab, true);
    const stopLine = readTab(tab.id)?.saveError ?? null;
    const retakes = sessionRetakes(tab.id);
    const dials = sceneSockets.length;
    await reloadFromDisk(tab);
    vi.advanceTimersByTime(5_000);
    const line = readTab(tab.id)?.saveError ?? null;

    expect({
      kept: sceneSessionFor(tab.id) === session,
      retakes: sessionRetakes(tab.id) - retakes,
      dials: sceneSockets.length - dials,
      missing: readTab(tab.id)?.fileMissing != null,
      unsaved: readTab(tab.id)?.unresolvedLiveSave === true,
      reloadLine: line !== null && line !== stopLine,
      reads: reads.paths,
    }).toEqual({ kept: true, retakes: 0, dials: 0, missing: true, unsaved: true, reloadLine: true, reads: [] });
  });

  test("a conflicted board stopped as unable to verify the board and still on its canvas, then Reload from disk resolved through the resolve route with the disk's text, its host taking a session again only when told to: it is told to, and the session its canvas takes then dials with an id of its own", async () => {
    routeFor("resolve");
    const tab = installBoard();
    const { session, canvas, client } = stoppedBoard(tab, true);
    const before = sessionRetakes(tab.id);
    const dials = sceneSockets.length;
    await reloadFromDisk(tab);
    const retook = sessionRetakes(tab.id) !== before;
    if (retook) {
      session.unbindCanvas(canvas);
      releaseSceneSession(tab.id);
      bindFakeCanvas(acquireSceneSession(readTab(tab.id)!)!);
    }
    vi.advanceTimersByTime(5_000);

    expect({ retook, dials: sceneSockets.length - dials, ownId: lastSceneSocket().query().get("client") !== client })
      .toEqual({ retook: true, dials: 1, ownId: true });
  });

  test("a conflicted board live on its canvas, then Reload from disk resolved through the resolve route with the disk's text: its host is not told to take a session again, and the canvas keeps its session and dials nothing (control)", async () => {
    routeFor("resolve");
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE, conflicted: true }));
    const before = sessionRetakes(tab.id);
    const dials = sceneSockets.length;
    await reloadFromDisk(tab);
    vi.advanceTimersByTime(5_000);

    expect({ retakes: sessionRetakes(tab.id) - before, kept: sceneSessionFor(tab.id) === session, dials: sceneSockets.length - dials, content: readTab(tab.id)?.content })
      .toEqual({ retakes: 0, kept: true, dials: 0, content: ON_DISK });
  });

  /// Every write of the tab's text handed to fetch, answered as written: its path, its text and the file time it names.
  function writesThrough(): { path: string; text: unknown; token: string | null }[] {
    const writes: { path: string; text: unknown; token: string | null }[] = [];
    setFetchImpl(async (input, init) => {
      if (init?.method !== "PUT") return new Response("{}", { status: 200 });
      const url = new URL(input, "http://page.test");
      const path = decodeURIComponent(url.pathname.slice(url.pathname.indexOf("/api/fs/") + "/api/fs/".length));
      writes.push({ path, text: init.body, token: url.searchParams.get("expected_mtime_ns") });
      return new Response(JSON.stringify({ mtime: 5, mtime_ns: "5000000000" }), { status: 200, headers: { "content-type": "application/json" } });
    });
    return writes;
  }

  /// What the tab shows: its text, its file time, its save line, whether it reads unsaved, and what a close would protect it for.
  const shown = (tab: FileTab) => {
    const now = readTab(tab.id)!;
    return { content: now.content, token: now.savedMtimeNs ?? null, line: now.saveError ?? null, unsaved: now.unresolvedLiveSave === true, risks: [...riskReasons(now)] };
  };

  /// Text typed in Source, its Cmd+S let in.
  async function typeAndSaveInSource(tab: FileTab): Promise<void> {
    toSource(tab);
    expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
    await cmdS(tab);
  }

  test.each([
    ["read by a load", "load", "3000000000"],
    ["resolved through the resolve route with the disk's text", "resolve", "4000000000"],
  ] as const)("a board stopped as unable to verify the board with a stroke's push in doubt, its canvas let go with the linger, then Reload from disk %s inside it: at once and past the linger the tab shows the disk's text and file time, no save line, no unsaved mark and nothing a close protects, and a Cmd+S in Source of text typed there writes it once over that time", async (_case, route, token) => {
    routeFor(route);
    const writes = writesThrough();
    const tab = installBoard();
    const { session, canvas } = stoppedBoard(tab, route === "resolve", "in doubt");
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    await reloadFromDisk(tab);
    const atOnce = shown(tab);
    await vi.advanceTimersByTimeAsync(300);
    const pastLinger = shown(tab);
    await typeAndSaveInSource(tab);

    const reloaded = { content: ON_DISK, token, line: null, unsaved: false, risks: [] };
    expect({ atOnce, pastLinger, writes, line: readTab(tab.id)?.saveError ?? null })
      .toEqual({ atOnce: reloaded, pastLinger: reloaded, writes: [{ path: A, text: TYPED, token }], line: null });
  });

  test.each([
    ["read by a load", "load", "3000000000"],
    ["resolved through the resolve route with the disk's text", "resolve", "4000000000"],
  ] as const)("a board stopped as unable to verify the board with a stroke's push in doubt, still on its canvas, then Reload from disk %s: at once and in Source the tab shows the disk's text and file time, no save line, no unsaved mark and nothing a close protects, and a Cmd+S in Source of text typed there writes it once over that time", async (_case, route, token) => {
    routeFor(route);
    const writes = writesThrough();
    const tab = installBoard();
    stoppedBoard(tab, route === "resolve", "in doubt");
    await reloadFromDisk(tab);
    const atOnce = shown(tab);
    toSource(tab);
    const inSource = shown(tab);
    expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
    await cmdS(tab);

    const reloaded = { content: ON_DISK, token, line: null, unsaved: false, risks: [] };
    expect({ atOnce, inSource, writes, saved: shown(tab) }).toEqual({
      atOnce: reloaded,
      inSource: reloaded,
      writes: [{ path: A, text: TYPED, token }],
      saved: { content: TYPED, token: "5000000000", line: null, unsaved: false, risks: [] },
    });
  });

  test("a board stopped as unable to verify the board with a stroke's push in doubt, still on its canvas and no Reload taken: a Cmd+S there and one in Source of text typed there write nothing, and the tab keeps its text and file time, its stop line, its unsaved mark and the push in doubt a close protects (control)", async () => {
    const reads = fileReads();
    const writes = writesThrough();
    const tab = installBoard();
    stoppedBoard(tab, false, "in doubt");
    const stopLine = readTab(tab.id)?.saveError ?? null;
    await cmdS(tab);
    const onCanvas = shown(tab);
    await typeAndSaveInSource(tab);

    expect({ onCanvas, inSource: shown(tab), writes, reads: reads.paths }).toEqual({
      onCanvas: { content: SCENE_BUFFER, token: SCENE_MTIME, line: stopLine, unsaved: true, risks: ["unsaved-mark", "unresolved-push"] },
      inSource: { content: TYPED, token: SCENE_MTIME, line: stopLine, unsaved: true, risks: ["unsaved-text", "unsaved-mark", "save", "unresolved-push"] },
      writes: [],
      reads: [],
    });
  });

  test("a board stopped as unable to verify the board with a stroke's push acked as changing the scene and not yet written, its canvas let go with the linger, then Reload from disk read by a load inside it: at once and past the linger the tab shows the disk's text and file time, no save line, no unsaved mark and nothing a close protects (control)", async () => {
    const reads = routeFor("load");
    const tab = installBoard();
    const { session, canvas } = stoppedBoard(tab, false, "acked unwritten");
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    await reloadFromDisk(tab);
    const atOnce = shown(tab);
    await vi.advanceTimersByTimeAsync(300);

    const reloaded = { content: ON_DISK, token: "3000000000", line: null, unsaved: false, risks: [] };
    expect({ atOnce, pastLinger: shown(tab), reads: reads.paths }).toEqual({ atOnce: reloaded, pastLinger: reloaded, reads: [A] });
  });
});

describe("a board's claims when the Reload replaces nothing", () => {
  test.each([
    ["its Cmd+S refused as the conflict and the question left unanswered", "unanswered"],
    ["its Cmd+S refused as the conflict, then Reload, whose read fails", "failed"],
  ] as const)("red picked while the board's socket is down, Source at once with text typed, %s; the Source text put back to the saved text, back on the canvas 100 ms after the switch: the next session offers red (control)", async (_case, how) => {
    filesRoute(conflict(false));
    const reads = fileReads({ fails: new ApiError(500, "the read failed") });
    const tab = installBoard();
    redThenSource(tab);
    await cmdS(tab);
    if (how === "failed") {
      await reloadConflictedTab();
      expect(reads.paths, "fixture: the Reload read the file").toEqual([A]);
    }
    expect(setTabContentByPerson(readTab(tab.id)!, readTab(tab.id)!.saved)).toBe("applied");
    await vi.advanceTimersByTimeAsync(100);
    const { sock } = backOnCanvas(tab, WHITE);

    expect(sock.frames("push").map((f) => f.appState)).toEqual([{ ...WHITE, ...RED }]);
  });
});

describe("a board's check of its file after a refused attach, once Reload from disk resolves the disk conflict through the resolve route", () => {
  afterEach(() => forgetFileChecksForTests());

  /// The resolve route's answer to a Reload that takes the disk's scene, naming the file's time.
  const TOOK_DISK = { path: A, content: drawing(WHITE), mtime: 4, mtime_ns: "4000000000", authority_version: 4, writable: true } as FileResponse;

  /// The first wait before a check whose read said nothing asks again.
  const FIRST_RETRY_MS = 1_000;

  /// Every read of the whole file parked until answered by hand: 404, or a failure that says nothing.
  function parkReads(): { path: string; answer(how: "gone" | "failed"): void }[] {
    const parked: { path: string; answer(how: "gone" | "failed"): void }[] = [];
    vi.mocked(api.read).mockImplementation((path: string) => new Promise<FileResponse>((_resolve, reject) => {
      parked.push({ path, answer: (how) => reject(how === "gone" ? new ApiError(404, `not found: ${path}`) : new ApiError(500, "disk on fire")) });
    }));
    return parked;
  }

  /// Move time on until a socket is dialed after the ones there are now, and hand it back.
  function nextDial(): FakeSceneSocket {
    const dials = sceneSockets.length;
    for (let waited = 0; sceneSockets.length === dials && waited < 30_000; waited += 50) vi.advanceTimersByTime(50);
    expect(sceneSockets.length).toBe(dials + 1);
    return lastSceneSocket();
  }

  /// A board taken live whose first snapshot holds a disk conflict, a stroke of its pushed and acked, then its socket lost and the next one's attach refused for good, which begins the check of its file.
  function conflictedThenRefused(tab: FileTab): void {
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE, conflicted: true }));
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    sock.frame({ type: "push-ok", changed: false, version: 1 });
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
    next.closeFromServer(1008);
  }

  /// Reload from disk of the tab, its question answered yes.
  async function reloadFromDisk(tab: FileTab): Promise<void> {
    const reloading = forceReloadFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    expect(confirmState.open, "fixture: Reload from disk asks first").toBe(true);
    resolveConfirm(true);
    await reloading;
  }

  /// Every write of the tab's text handed to fetch, answered as written: its path, its text and the file time it names.
  function writesThrough(): { path: string; text: unknown; token: string | null }[] {
    const writes: { path: string; text: unknown; token: string | null }[] = [];
    setFetchImpl(async (input, init) => {
      if (init?.method !== "PUT") return new Response("{}", { status: 200 });
      const url = new URL(input, "http://page.test");
      const path = decodeURIComponent(url.pathname.slice(url.pathname.indexOf("/api/fs/") + "/api/fs/".length));
      writes.push({ path, text: init.body, token: url.searchParams.get("expected_mtime_ns") });
      return new Response(JSON.stringify({ mtime: 5, mtime_ns: "5000000000" }), { status: 200, headers: { "content-type": "application/json" } });
    });
    return writes;
  }

  /// What the tab shows of its file once the check's read has answered: whether it is missing its file, its file time, whether it holds text a check has not answered for, and its save line.
  const fileOf = (tab: FileTab) => ({
    missing: readTab(tab.id)?.fileMissing != null,
    token: readTab(tab.id)?.savedMtimeNs ?? null,
    unchecked: holdsUncheckedFileText(readTab(tab.id)!),
    line: readTab(tab.id)?.saveError ?? null,
  });

  /// How the board stands when the check's read answers: on its canvas, in Source, or in Source and back on its canvas with a new session after the Reload.
  type Where = "canvas" | "source" | "back";

  /// A conflicted board whose attach is refused, standing `where`, its check's read answered `first` (out until the Reload where null), then Reload from disk resolving through the resolve route (none where `reloads` is false), then the check's latest read answering 404 where it is still out, past any wait to ask again; then text typed in Source and an autosave come due: what the tab shows of its file, the reads of the file, and the writes.
  async function checkAcrossReload(where: Where, how: { first?: "failed"; reloads?: boolean } = {}) {
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(TOOK_DISK);
    const parked = parkReads();
    const writes = writesThrough();
    const tab = installBoard();
    conflictedThenRefused(tab);
    await vi.advanceTimersByTimeAsync(0);
    expect(parked.map((r) => r.path), "fixture: the check's read is out").toEqual([A]);
    if (how.first !== undefined) {
      parked[0]!.answer(how.first);
      await vi.advanceTimersByTimeAsync(0);
    }
    if (where !== "canvas") toSource(tab);
    if (how.reloads !== false) {
      await reloadFromDisk(tab);
      expect(readTab(tab.id)?.savedMtimeNs, "fixture: the Reload installed the disk's text").toBe("4000000000");
    }
    if (where === "back") {
      readTab(tab.id)!.mode = "canvas";
      sceneBoardBack(readTab(tab.id)!);
      expect(acquireSceneSession(readTab(tab.id)!), "fixture: a new session takes the board").not.toBeNull();
    }
    if (how.first !== undefined) {
      await vi.advanceTimersByTimeAsync(FIRST_RETRY_MS);
      expect(parked.length, "fixture: past its wait the check asks nothing again").toBe(1);
    }
    parked.at(-1)!.answer("gone");
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(FIRST_RETRY_MS * 4);
    const answered = fileOf(tab);
    if (readTab(tab.id)!.mode !== "source") toSource(tab);
    expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
    scheduleAutosave(PANE, tab.id);
    await vi.advanceTimersByTimeAsync(1_000);
    return { answered, reads: parked.length, writes };
  }

  /// The tab keeps its file and the Reload's file time, holds no text left unchecked and shows no save line, and an autosave of text typed in Source writes it once over that time.
  const keptOverReload = (reads: number) => ({
    answered: { missing: false, token: "4000000000", unchecked: false, line: null },
    reads,
    writes: [{ path: A, text: TYPED, token: "4000000000" }],
  });

  test.each([
    ["a conflicted board on its canvas, its session degraded, whose attach is refused: its check's read still out as Reload from disk installs the disk's text through the resolve route, then the read answers 404: the tab keeps its file and the Reload's file time, holds no text left unchecked, shows no save line, and an autosave of text typed in Source writes it once over that time", "canvas"],
    ["a conflicted board left for Source whose attach was refused: its check's read still out as Reload from disk installs the disk's text through the resolve route, then the read answers 404: the tab keeps its file and the Reload's file time, holds no text left unchecked, shows no save line, and an autosave of text typed in Source writes it once over that time", "source"],
  ] as const)("%s", async (_case, where) => {
    expect(await checkAcrossReload(where)).toEqual(keptOverReload(1));
  });

  test("a conflicted board left for Source whose attach was refused: its check's read failing with no 404, its wait to ask again armed as Reload from disk installs the disk's text through the resolve route: past that wait nothing is read again, and the tab keeps its file and the Reload's file time, holds no text left unchecked, shows no save line, and an autosave of text typed in Source writes it once over that time", async () => {
    expect(await checkAcrossReload("source", { first: "failed" })).toEqual(keptOverReload(1));
  });

  test("a conflicted board left for Source whose attach was refused: its check's read still out as Reload from disk installs the disk's text through the resolve route and the board comes back on its canvas with a new session, then the read answers 404: the tab keeps its file and the Reload's file time, holds no text left unchecked, shows no save line, and an autosave of text typed in Source writes it once over that time (regression control)", async () => {
    expect(await checkAcrossReload("back")).toEqual(keptOverReload(1));
  });

  test.each([
    ["a conflicted board on its canvas, its session degraded, whose attach is refused, with no Reload: its check's read answers 404, and the tab is missing its file with its file time kept and holds no text left unchecked (control)", "canvas"],
    ["a conflicted board left for Source whose attach was refused, with no Reload: its check's read answers 404, and the tab is missing its file with its file time kept and holds no text left unchecked (control)", "source"],
  ] as const)("%s", async (_case, where) => {
    const { answered } = await checkAcrossReload(where, { reloads: false });

    expect(answered).toEqual({ missing: true, token: SCENE_MTIME, unchecked: false, line: null });
  });

  /// A conflicted board whose attach is refused, its check's read failing with no 404 so that its wait to ask again is armed, then left for Source; Reload from disk resolving through the resolve route where `reloads`, and where `back` the board back on its canvas with a new session; then that wait passed: the tab, the reads parked, and, as the wait passes, the reads sent and whether the tab holds text a check has not answered for.
  async function retryAfter(where: "source" | "back", reloads: boolean) {
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(TOOK_DISK);
    const parked = parkReads();
    const tab = installBoard();
    conflictedThenRefused(tab);
    await vi.advanceTimersByTimeAsync(0);
    expect(parked.map((r) => r.path), "fixture: the check's read is out").toEqual([A]);
    parked[0]!.answer("failed");
    await vi.advanceTimersByTimeAsync(0);
    toSource(tab);
    if (reloads) {
      await reloadFromDisk(tab);
      expect(readTab(tab.id)?.savedMtimeNs, "fixture: the Reload installed the disk's text").toBe("4000000000");
    }
    if (where === "back") {
      readTab(tab.id)!.mode = "canvas";
      sceneBoardBack(readTab(tab.id)!);
      expect(acquireSceneSession(readTab(tab.id)!), "fixture: a new session takes the board").not.toBeNull();
    }
    await vi.advanceTimersByTimeAsync(FIRST_RETRY_MS);
    return { tab, parked, atWait: { reads: parked.length, unchecked: holdsUncheckedFileText(readTab(tab.id)!) } };
  }

  test.each([
    ["", "source"],
    [", and the board back on its canvas with a new session", "back"],
  ] as const)("a conflicted board left for Source whose attach was refused: its check's read failing with no 404, its wait to ask again armed as Reload from disk installs the disk's text through the resolve route%s: past that wait no read is sent and the tab holds no text left unchecked", async (_case, where) => {
    const { atWait } = await retryAfter(where, true);

    expect(atWait).toEqual({ reads: 1, unchecked: false });
  });

  test("a conflicted board left for Source whose attach was refused, with no Reload: its check's read failing with no 404, past its wait to ask again the read is sent again and the tab holds text left unchecked while it is out, and its 404 marks the tab missing its file (control)", async () => {
    const { tab, parked, atWait } = await retryAfter("source", false);
    parked.at(-1)!.answer("gone");
    await vi.advanceTimersByTimeAsync(0);

    expect({ atWait, missing: readTab(tab.id)?.fileMissing != null, unchecked: holdsUncheckedFileText(readTab(tab.id)!) })
      .toEqual({ atWait: { reads: 2, unchecked: true }, missing: true, unchecked: false });
  });
});

describe("a board's check of its file after the watcher's word that it was removed, once Reload from disk resolves the disk conflict through the resolve route", () => {
  afterEach(() => forgetFileChecksForTests());

  /// The resolve route's answer to a Reload that takes the disk's scene, naming the file's time.
  const TOOK_DISK = { path: A, content: drawing(WHITE), mtime: 4, mtime_ns: "4000000000", authority_version: 4, writable: true } as FileResponse;

  /// Every read of the whole file parked until answered by hand: 404, or a failure that says nothing.
  function parkReads(): { path: string; answer(how: "gone" | "failed"): void }[] {
    const parked: { path: string; answer(how: "gone" | "failed"): void }[] = [];
    vi.mocked(api.read).mockImplementation((path: string) => new Promise<FileResponse>((_resolve, reject) => {
      parked.push({ path, answer: (how) => reject(how === "gone" ? new ApiError(404, `not found: ${path}`) : new ApiError(500, "disk on fire")) });
    }));
    return parked;
  }

  /// Reload from disk of the tab, its question answered yes.
  async function reloadFromDisk(tab: FileTab): Promise<void> {
    const reloading = forceReloadFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    expect(confirmState.open, "fixture: Reload from disk asks first").toBe(true);
    resolveConfirm(true);
    await reloading;
  }

  /// What the tab shows of its file once the watcher's read has answered: whether it is missing its file, its file time, and whether it holds text a check has not answered for.
  const checkedFileOf = (tab: FileTab) => ({
    missing: readTab(tab.id)?.fileMissing != null,
    token: readTab(tab.id)?.savedMtimeNs ?? null,
    unchecked: holdsUncheckedFileText(readTab(tab.id)!),
  });

  /// A conflicted board taken live, all its pane's tabs closed at once with its session let go, and the tab reopened in Source with text typed there; the watcher's word that its file was removed heard before the close and handed to the reopened tab by a frame on the closed tab's socket ("late"), heard by the reopened tab itself ("own"), or not heard ("none"); past the word's wait its read is out, every read parked: the reopened tab and the reads.
  async function reopenedUnderWord(word: "late" | "own" | "none") {
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE, conflicted: true }));
    const parked = parkReads();
    vi.spyOn(api, "search").mockResolvedValue([]);
    if (word === "late") scheduleMissingFileCheck(tab.id, A);
    expect(await closeTabsInPane(PANE, { force: true })).toBe(true);
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    expect(reopenClosedTab()).toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    reopened.mode = "source";
    expect(setTabContentByPerson(reopened, TYPED)).toBe("applied");
    if (word === "own") scheduleMissingFileCheck(reopened.id, A);
    if (word === "late") sock.frame({ type: "cursor", id: 7, w: "peer", x: 1, y: 2 });
    await vi.advanceTimersByTimeAsync(420);
    expect(parked.length, "fixture: the word's read is out").toBe(word === "none" ? 0 : 1);
    return { tab: reopened, parked };
  }

  /// Reload from disk of the reopened tab resolving through the resolve route, checked as installing the disk's text and file time.
  async function reloadThroughResolve(tab: FileTab): Promise<void> {
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(TOOK_DISK);
    await reloadFromDisk(tab);
    expect({ resolves: resolve.mock.calls.length, token: readTab(tab.id)?.savedMtimeNs }, "fixture: the Reload installed the disk's text through the resolve route")
      .toEqual({ resolves: 1, token: "4000000000" });
  }

  test.each([
    ["heard before the close and handed to the reopened tab by a frame on the closed tab's socket", "late"],
    ["heard by the reopened tab itself", "own"],
  ] as const)("a conflicted board closed and reopened in Source with text typed there, the watcher's word that its file was removed %s: its read still out as Reload from disk installs the disk's text through the resolve route, then the read answers 404: the tab keeps its file and the Reload's file time and holds no text left unchecked", async (_case, word) => {
    const { tab, parked } = await reopenedUnderWord(word);
    await reloadThroughResolve(tab);
    parked[0]!.answer("gone");
    await vi.advanceTimersByTimeAsync(1_000);

    expect(checkedFileOf(tab)).toEqual({ missing: false, token: "4000000000", unchecked: false });
  });

  test.each([
    ["heard before the close and handed to the reopened tab by a frame on the closed tab's socket", "late"],
    ["heard by the reopened tab itself", "own"],
  ] as const)("a conflicted board closed and reopened in Source with text typed there, the watcher's word that its file was removed %s: its read answers 404 before Reload from disk installs the disk's text through the resolve route, and the tab keeps its file and the Reload's file time and holds no text left unchecked (control)", async (_case, word) => {
    const { tab, parked } = await reopenedUnderWord(word);
    parked[0]!.answer("gone");
    await vi.advanceTimersByTimeAsync(0);
    await reloadThroughResolve(tab);
    await vi.advanceTimersByTimeAsync(1_000);

    expect(checkedFileOf(tab)).toEqual({ missing: false, token: "4000000000", unchecked: false });
  });

  test.each([
    ["heard before the close and handed to the reopened tab by a frame on the closed tab's socket", "late"],
    ["heard by the reopened tab itself", "own"],
  ] as const)("a conflicted board closed and reopened in Source with text typed there, the watcher's word that its file was removed %s, with no Reload: its read answers 404, and the tab is missing its file with its file time kept and holds no text left unchecked (control)", async (_case, word) => {
    const { tab, parked } = await reopenedUnderWord(word);
    parked[0]!.answer("gone");
    await vi.advanceTimersByTimeAsync(1_000);

    expect(checkedFileOf(tab)).toEqual({ missing: true, token: SCENE_MTIME, unchecked: false });
  });

  test("a conflicted board closed and reopened in Source with text typed there, Reload from disk installing the disk's text through the resolve route, then text typed again and the watcher's word that its file was removed heard by the tab: its read answers 404, and the tab is missing its file with the Reload's file time kept and holds no text left unchecked (control)", async () => {
    const { tab, parked } = await reopenedUnderWord("none");
    await reloadThroughResolve(tab);
    expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
    scheduleMissingFileCheck(tab.id, A);
    await vi.advanceTimersByTimeAsync(420);
    expect(parked.length, "fixture: the word's read is out").toBe(1);
    parked[0]!.answer("gone");
    await vi.advanceTimersByTimeAsync(1_000);

    expect(checkedFileOf(tab)).toEqual({ missing: true, token: "4000000000", unchecked: false });
  });
});

describe("a board stopped for its tab's life, closed and reopened", () => {
  /// Move time on until a socket is dialed after the ones there are now, and hand it back.
  function nextDial(): FakeSceneSocket {
    const dials = sceneSockets.length;
    for (let waited = 0; sceneSockets.length === dials && waited < 30_000; waited += 50) vi.advanceTimersByTime(50);
    expect(sceneSockets.length).toBe(dials + 1);
    return lastSceneSocket();
  }

  /// A board taken live, its first snapshot echoed (holding a disk conflict where `conflicted`), a stroke's push on the wire with no answer where `inDoubt`, its socket lost and the next one refused as unable to verify the board: the stopped session, its board, and the stop's save line.
  function stoppedBoard(tab: FileTab, how: { conflicted?: boolean; inDoubt?: boolean } = {}): { session: SceneSession; canvas: FakeCanvas; stopLine: string | null } {
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE, conflicted: how.conflicted === true }));
    if (how.inDoubt === true) {
      canvas.pending = [sceneElement("stroke")];
      canvas.flushPendingLocal();
      expect(session.closeReading().pushInFlight, "fixture: the stroke's push is on the wire").toBe(true);
    }
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame({ type: "error", reason: "move-unverified", message: "move-unverified" });
    const stopLine = readTab(tab.id)?.saveError ?? null;
    expect({ line: stopLine !== null, unsaved: readTab(tab.id)?.unresolvedLiveSave }, "fixture: the board stopped").toEqual({ line: true, unsaved: true });
    return { session, canvas, stopLine };
  }

  /// Reload from disk of the tab, its question answered yes.
  async function reloadFromDisk(tab: FileTab): Promise<void> {
    const reloading = forceReloadFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    expect(confirmState.open, "fixture: Reload from disk asks first").toBe(true);
    resolveConfirm(true);
    await reloading;
  }

  /// The tab closed and reopened under its id: the reopened tab as the layout holds it.
  async function closeAndReopen(tab: FileTab): Promise<FileTab> {
    const life = tab.tabLifetimeId;
    await closeTab(PANE, tab.id, { force: true });
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== life, loading: reopened.loading }, "fixture: the reopened tab is another life, done loading").toEqual({ newLife: true, loading: false });
    return reopened;
  }

  /// The tab's save line, and whether it reads unsaved.
  const lineOf = (tab: FileTab) => ({ line: readTab(tab.id)?.saveError ?? null, unsaved: readTab(tab.id)?.unresolvedLiveSave === true });

  /// The reopened board on its canvas, a session taken and a board bound to it, its first snapshot echoed; then a stroke drawn, its push acked as changing the scene and flushed clean: what the tab shows once the session attaches, while the stroke's push is out, and once it is flushed.
  function liveAgain(tab: FileTab) {
    const session = acquireSceneSession(readTab(tab.id)!);
    expect(session, "fixture: the reopened board takes a session").not.toBeNull();
    const canvas = bindFakeCanvas(session!);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    const attached = lineOf(tab);
    canvas.pending = [sceneElement("after", 2)];
    canvas.flushPendingLocal();
    expect(sock.frames("push").length, "fixture: the stroke's push is out").toBe(1);
    const strokeOut = lineOf(tab);
    sock.frame({ type: "push-ok", changed: true, version: 1 });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "5000000000" });
    return { attached, strokeOut, flushed: lineOf(tab) };
  }

  /// No save line, the tab read saved.
  const clean = { line: null, unsaved: false };

  test.each([
    ["on its canvas", false],
    ["with its canvas let go at once", true],
  ] as const)("a board stopped as unable to verify the board, closed %s and reopened: the reopened tab shows no save line though it still reads unsaved, and it shows none once its new session attaches, while a stroke's push is out, or once that stroke is flushed", async (_case, letGo) => {
    const tab = installBoard();
    const { session, canvas } = stoppedBoard(tab);
    if (letGo) {
      session.unbindCanvas(canvas);
      releaseSceneSession(tab.id, { immediate: true });
    }
    const reopened = await closeAndReopen(tab);
    const atReopen = lineOf(reopened);

    expect({ atReopen, ...liveAgain(reopened) }).toEqual({ atReopen: { line: null, unsaved: true }, attached: clean, strokeOut: clean, flushed: clean });
  });

  test("a board stopped as unable to verify the board with a stroke's push in doubt, closed on its canvas and reopened: the reopened tab's save line says the push is unconfirmed, and it shows none once its new session attaches, while a stroke's push is out, or once that stroke is flushed (regression control)", async () => {
    const tab = installBoard();
    stoppedBoard(tab, { inDoubt: true });
    const reopened = await closeAndReopen(tab);
    const atReopen = lineOf(reopened);

    expect({ atReopen, ...liveAgain(reopened) }).toEqual({ atReopen: { line: UNRESOLVED_LIVE_PUSH_REASON, unsaved: true }, attached: clean, strokeOut: clean, flushed: clean });
  });

  test("a conflicted board stopped as unable to verify the board, then Reload from disk whose resolve answer meets no file, closed and reopened: the reopened tab is still missing its file and keeps the line the Reload left (control)", async () => {
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({ path: A, content: ON_DISK, mtime: null, mtime_ns: null, authority_version: 4, writable: true, removed: true } as unknown as FileResponse);
    const tab = installBoard();
    const { stopLine } = stoppedBoard(tab, { conflicted: true });
    await reloadFromDisk(tab);
    const left = lineOf(tab).line;
    expect({ missing: readTab(tab.id)?.fileMissing != null, other: left !== null && left !== stopLine }, "fixture: the Reload met no file, and its line replaced the stop's").toEqual({ missing: true, other: true });
    const reopened = await closeAndReopen(tab);

    expect({ missing: reopened.fileMissing != null, ...lineOf(reopened) }).toEqual({ missing: true, line: left, unsaved: true });
  });

  test("a board stopped as unable to verify the board, closed and reopened, whose new session's first dial is refused the same way: the reopened tab shows the stop's line and reads unsaved (control)", async () => {
    const tab = installBoard();
    const { stopLine } = stoppedBoard(tab);
    const reopened = await closeAndReopen(tab);
    const session = acquireSceneSession(reopened);
    expect(session, "fixture: the reopened board takes a session").not.toBeNull();
    bindFakeCanvas(session!);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame({ type: "error", reason: "move-unverified", message: "move-unverified" });

    expect(lineOf(reopened)).toEqual({ line: stopLine, unsaved: true });
  });
});

describe("a board stopped for its tab's life, closed with its session left to the release's linger and reopened inside it", () => {
  /// Move time on until a socket is dialed after the ones there are now, and hand it back.
  function nextDial(): FakeSceneSocket {
    const dials = sceneSockets.length;
    for (let waited = 0; sceneSockets.length === dials && waited < 30_000; waited += 50) vi.advanceTimersByTime(50);
    expect(sceneSockets.length).toBe(dials + 1);
    return lastSceneSocket();
  }

  /// What the board's lost socket leaves of a stroke: none drawn, its push on the wire with no answer, or its push acked as changing the scene and not yet written.
  type Stroke = "none" | "in doubt" | "acked unwritten";

  /// A board taken live, its first snapshot echoed, a stroke drawn where `stroke` says, its socket lost and the next one refused as unable to verify the board: the stopped session, its board, its id and the stop's save line.
  function stoppedBoard(tab: FileTab, stroke: Stroke): { session: SceneSession; canvas: FakeCanvas; client: string | null; stopLine: string | null } {
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    if (stroke !== "none") {
      canvas.pending = [sceneElement("stroke")];
      canvas.flushPendingLocal();
      expect(session.closeReading().pushInFlight, "fixture: the stroke's push is on the wire").toBe(true);
    }
    if (stroke === "acked unwritten") {
      sock.frame({ type: "push-ok", changed: true, version: 2 });
      expect(session.closeReading().ownPushUnflushed, "fixture: the stroke's push is acked and not yet written").toBe(true);
    }
    sock.closeFromServer(1006);
    const next = nextDial();
    next.open();
    next.hello();
    next.frame({ type: "error", reason: "move-unverified", message: "move-unverified" });
    const stopLine = readTab(tab.id)?.saveError ?? null;
    expect({ line: stopLine !== null, unsaved: readTab(tab.id)?.unresolvedLiveSave }, "fixture: the board stopped").toEqual({ line: true, unsaved: true });
    return { session, canvas, client: sock.query().get("client"), stopLine };
  }

  /// How the tab goes with its session left to its host's lingering release: every tab of its pane closed at once, or its pane closed with that release kept.
  type Close = "close all" | "close pane";

  /// The tab closed by `how`, its host then tearing its board down with the release's linger, and the tab reopened under its id inside that linger: the reopened tab as the layout holds it.
  async function closeLeftToLingerAndReopen(tab: FileTab, how: Close, session: SceneSession, canvas: FakeCanvas): Promise<FileTab> {
    const life = tab.tabLifetimeId;
    const closed = how === "close all" ? await closeTabsInPane(PANE, { force: true }) : await closePane(PANE, { force: true, linger: true });
    expect({ closed, kept: sceneSessionFor(tab.id) === session }, "fixture: the tab closed and its session was not let go").toEqual({ closed: true, kept: true });
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== life, loading: reopened.loading, lingers: sceneSessionFor(tab.id) === session }, "fixture: the reopened tab is another life, done loading, inside the closed one's linger").toEqual({ newLife: true, loading: false, lingers: true });
    return reopened;
  }

  test.each([
    ["", "all its pane's tabs closed at once", "close all", "none"],
    [" with a stroke's push in doubt", "all its pane's tabs closed at once", "close all", "in doubt"],
    ["", "its pane closed with the release's linger kept", "close pane", "none"],
  ] as const)("a board stopped as unable to verify the board%s, %s, its canvas left to the release's linger, then reopened on its canvas inside the linger: the reopened board dials a session of its own with an id other than the stopped one, attaches with no save line and nothing unsaved, and its next stroke goes out on that socket", async (_with, _how, how, stroke) => {
    const tab = installBoard();
    const { session, canvas, client } = stoppedBoard(tab, stroke);
    const reopened = await closeLeftToLingerAndReopen(tab, how, session, canvas);
    const dials = sceneSockets.length;
    const live = acquireSceneSession(reopened);
    expect(live, "fixture: the reopened board takes a session").not.toBeNull();
    const board = bindFakeCanvas(live!);
    const dialed = sceneSockets.length - dials;
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    const attached = { state: readTab(tab.id)?.doc?.state ?? null, line: readTab(tab.id)?.saveError ?? null, unsaved: readTab(tab.id)?.unresolvedLiveSave === true };
    board.pending = [sceneElement("after", 2)];
    board.flushPendingLocal();

    expect({ another: live !== session, dialed, ownId: sock.query().get("client") !== client, attached, pushes: sock.frames("push").length }).toEqual({
      another: true, dialed: 1, ownId: true, attached: { state: "attached", line: null, unsaved: false }, pushes: 1,
    });
  });

  test.each([
    ["a stroke's push in doubt", "in doubt"],
    ["a stroke's push acked as changing the scene and not yet written", "acked unwritten"],
  ] as const)("a board stopped as unable to verify the board with %s, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger with no canvas taking a session, shown in Source and Reload from disk read by a load there: past the linger the tab shows the disk's text with no save line and no unsaved mark, a close protects nothing, and a Cmd+S of text typed in Source writes it once", async (_with, stroke) => {
    vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(404, "no session holds the path"));
    const reads = fileReads();
    const puts = filesRoute({ status: 200, body: { mtime: 5, mtime_ns: "5000000000" } });
    const tab = installBoard();
    const { session, canvas } = stoppedBoard(tab, stroke);
    const reopened = await closeLeftToLingerAndReopen(tab, "close all", session, canvas);
    reopened.mode = "source";
    const reloading = forceReloadFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    expect(confirmState.open, "fixture: Reload from disk asks first").toBe(true);
    resolveConfirm(true);
    await reloading;
    expect({ reads: reads.paths, content: readTab(tab.id)?.content, lingers: sceneSessionFor(tab.id) === session }, "fixture: the Reload read the file inside the linger").toEqual({ reads: [A], content: ON_DISK, lingers: true });
    vi.advanceTimersByTime(300);
    const t = readTab(tab.id)!;
    const pastLinger = { content: t.content, line: t.saveError ?? null, unsaved: t.unresolvedLiveSave === true, risks: [...riskReasons(t)] };
    expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
    await cmdS(tab);

    expect({ pastLinger, puts }).toEqual({ pastLinger: { content: ON_DISK, line: null, unsaved: false, risks: [] }, puts: [A] });
  });

  test("a live board, its canvas let go with the release's linger as the tab moves to another pane, then remounted there inside the linger: the board keeps its session and its socket, dials nothing and stays attached (control)", () => {
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    const other = splitPane(PANE, "row");
    expect(other, "fixture: a second pane").not.toBeNull();
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    moveTab(PANE, tab.id, other!);
    const dials = sceneSockets.length;
    const live = acquireSceneSession(readTab(tab.id)!);
    vi.advanceTimersByTime(5_000);

    expect({ same: live === session, dialed: sceneSockets.length - dials, socketKept: !sock.closedByClient, state: readTab(tab.id)?.doc?.state ?? null }).toEqual({
      same: true, dialed: 0, socketKept: true, state: "attached",
    });
  });

  test("a board stopped as unable to verify the board, its canvas let go with the release's linger as the tab moves to another pane, then remounted there inside the linger: the board keeps its stopped session, dials nothing and keeps the stop's line (control)", () => {
    const tab = installBoard();
    const { session, canvas, stopLine } = stoppedBoard(tab, "none");
    const other = splitPane(PANE, "row");
    expect(other, "fixture: a second pane").not.toBeNull();
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    moveTab(PANE, tab.id, other!);
    const dials = sceneSockets.length;
    const live = acquireSceneSession(readTab(tab.id)!);
    vi.advanceTimersByTime(5_000);

    expect({ same: live === session, dialed: sceneSockets.length - dials, line: readTab(tab.id)?.saveError ?? null }).toEqual({ same: true, dialed: 0, line: stopLine });
  });
});

describe("a live board closed with its session left to the release's linger and reopened inside it with no canvas taking a session", () => {
  /// What the board's socket holds of its stroke as the tab closes: the stroke's push on the wire with no answer, or that push acked as changing the scene and not yet written.
  type Stroke = "on the wire" | "acked unwritten";

  /// A live board, its first snapshot echoed, a stroke drawn and mirrored into the buffer, its push as `stroke` says, and, where `text` is given, the buffer then holding that text as its file does; every tab of its pane closed at once, its host tearing the board down with the release's linger, and the tab reopened under its id inside that linger, where nothing takes a session for it: the reopened tab as the layout holds it, and the closed tab's socket.
  async function reopenedInsideLinger(stroke: Stroke, text?: string): Promise<{ reopened: FileTab; sock: FakeSceneSocket }> {
    const tab = installBoard();
    const life = tab.tabLifetimeId;
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    readTab(tab.id)!.content = drawing(WHITE, "stroke");
    if (stroke === "acked unwritten") sock.frame({ type: "push-ok", changed: true, version: 2 });
    if (text !== undefined) {
      readTab(tab.id)!.content = text;
      readTab(tab.id)!.saved = text;
    }
    expect(await closeTabsInPane(PANE, { force: true }), "fixture: the tab closed").toBe(true);
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== life, lingers: sceneSessionFor(tab.id) === session, socketKept: !sock.closedByClient }, "fixture: the reopened tab is another life, inside the closed one's linger").toEqual({ newLife: true, lingers: true, socketKept: true });
    return { reopened, sock };
  }

  /// The files route as fetch reaches it, each write held until `answer` lets it land: the paths written.
  function heldWrites(): { puts: string[]; answer(): void } {
    const puts: string[] = [];
    const waiting: (() => void)[] = [];
    setFetchImpl(async (input, init) => {
      if (init?.method !== "PUT") return new Response("{}", { status: 200 });
      const url = new URL(input, "http://page.test");
      puts.push(decodeURIComponent(url.pathname.slice(url.pathname.indexOf("/api/fs/") + "/api/fs/".length)));
      await new Promise<void>((resolve) => waiting.push(resolve));
      return new Response(JSON.stringify({ mtime: 5, mtime_ns: "5000000000" }), { status: 200, headers: { "content-type": "application/json" } });
    });
    return { puts, answer: () => { for (const go of waiting.splice(0)) go(); } };
  }

  /// A live board, its first snapshot echoed, its socket then lost and each redial refused until past the reconnect grace, so its save waits for the socket to come back: the session and its board.
  function outagePausedBoard(tab: FileTab): { session: SceneSession; canvas: FakeCanvas } {
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    sock.closeFromServer(1006);
    for (let waited = 0; readTab(tab.id)?.doc?.state !== "degraded" && waited < 30_000; waited += 50) {
      const dials = sceneSockets.length;
      vi.advanceTimersByTime(50);
      if (sceneSockets.length > dials) lastSceneSocket().closeFromServer(1006);
    }
    expect({ state: readTab(tab.id)?.doc?.state, paused: isDocSavePaused(readTab(tab.id)!) }, "fixture: the board's save waits for its socket").toEqual({ state: "degraded", paused: true });
    return { session, canvas };
  }

  /// The files route as fetch reaches it: the first write refused as the disk fails it, and each later one written. The paths written.
  function firstWriteFails(): string[] {
    const puts: string[] = [];
    setFetchImpl(async (input, init) => {
      if (init?.method !== "PUT") return new Response("{}", { status: 200 });
      const url = new URL(input, "http://page.test");
      puts.push(decodeURIComponent(url.pathname.slice(url.pathname.indexOf("/api/fs/") + "/api/fs/".length)));
      const answer: WriteAnswer = puts.length === 1 ? { status: 500, body: { error: "disk on fire" } } : { status: 200, body: { mtime: 5, mtime_ns: "5000000000" } };
      return new Response(JSON.stringify(answer.body), { status: answer.status, headers: { "content-type": "application/json" } });
    });
    return puts;
  }

  /// A live board, its first snapshot echoed and a stroke's push acked as changing the scene and not yet written; a Cmd+S whose flush the server answers that it could not write the file, and whose classic write then fails, so the session degrades with its socket still open; then red picked on the degraded board, which no push carries, so the session holds it unconfirmed: the session and its board.
  async function degradedWithSocketUp(tab: FileTab): Promise<{ session: SceneSession; canvas: FakeCanvas }> {
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    readTab(tab.id)!.content = drawing(WHITE, "stroke");
    sock.frame({ type: "push-ok", changed: true, version: 2 });
    const saving = saveTabByPerson(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    sock.frame({ type: "flush", dirty: true, error: "disk full" });
    await vi.advanceTimersByTimeAsync(0);
    await saving;
    pick(canvas, RED);
    expect({ state: readTab(tab.id)?.doc?.state, socketKept: !sock.closedByClient, claimed: session.closeReading().appStateClaim, pushed: sock.frames("push").map((f) => f.appState ?? null) }, "fixture: the degraded session keeps its socket and holds red, which no push carries").toEqual({ state: "degraded", socketKept: true, claimed: true, pushed: [null] });
    return { session, canvas };
  }

  /// The tab's save line, and whether it reads unsaved.
  const lineOf = (tab: FileTab) => ({ line: readTab(tab.id)?.saveError ?? null, unsaved: readTab(tab.id)?.unresolvedLiveSave === true });

  /// The reopened tab's Cmd+S of the text typed, which the server's session takes and cannot write yet: what the tab shows after it, unsaved with that write's save line.
  async function unflushedCmdS(reopened: FileTab): Promise<{ line: string | null; unsaved: boolean }> {
    filesRoute({ status: 503, body: { error: "the file could not be written", code: "write_unflushed", authority_version: 9 } });
    expect(setTabContentByPerson(readTab(reopened.id)!, TYPED)).toBe("applied");
    await cmdS(reopened);
    const written = lineOf(reopened);
    expect({ line: written.line !== null, unsaved: written.unsaved }, "fixture: the write left the reopened tab unsaved with its line").toEqual({ line: true, unsaved: true });
    return written;
  }

  /// Past the linger, the reopened board on its canvas takes a session of its own with a board bound to it, and that session's socket opens and is greeted: the socket.
  function ownSessionPastLinger(reopened: FileTab, closed: FakeSceneSocket): FakeSceneSocket {
    vi.advanceTimersByTime(300);
    expect(sceneSessionFor(reopened.id), "fixture: the closed tab's session ended with its linger").toBeUndefined();
    const session = acquireSceneSession(readTab(reopened.id)!);
    expect(session, "fixture: the reopened board takes a session").not.toBeNull();
    bindFakeCanvas(session!);
    const sock = lastSceneSocket();
    expect(sock === closed, "fixture: the reopened board dials a socket of its own").toBe(false);
    sock.open();
    sock.hello();
    return sock;
  }

  test.each([
    ["a stroke's push on the wire", "on the wire", ["unsaved-text"]],
    ["a stroke's push acked as changing the scene and not yet written", "acked unwritten", []],
  ] as const)("a live board with %s, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger and shown in Source: while the closed tab's socket could still answer that push, and past the bound of a wait for it with no answer, a close of the reopened tab protects nothing but its own text, the tab shows no save line and no unsaved mark, and a Cmd+S of text typed in Source writes it once", async (_with, stroke, own) => {
    const puts = filesRoute({ status: 200, body: { mtime: 5, mtime_ns: "5000000000" } });
    const { reopened } = await reopenedInsideLinger(stroke);
    toSource(reopened);
    const inWait = [...riskReasons(readTab(reopened.id)!)];
    vi.advanceTimersByTime(4_500);
    const t = readTab(reopened.id)!;
    const pastBound = { line: t.saveError ?? null, unsaved: t.unresolvedLiveSave === true, risks: [...riskReasons(t)] };
    expect(setTabContentByPerson(readTab(reopened.id)!, TYPED)).toBe("applied");
    await cmdS(reopened);

    expect({ inWait, pastBound, puts }).toEqual({ inWait: own, pastBound: { line: null, unsaved: false, risks: own }, puts: [A] });
  });

  test("a live board with a stroke's push on the wire, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger and shown in Source, and that push acked as changing the scene and flushed on the closed tab's socket: the reopened tab keeps the version and the file time it was reopened with", async () => {
    const { reopened, sock } = await reopenedInsideLinger("on the wire");
    const base = { version: reopened.authorityVersion, mtime: reopened.savedMtimeNs };
    toSource(reopened);
    sock.frame({ type: "push-ok", changed: true, version: 7 });
    const acked = { version: readTab(reopened.id)?.authorityVersion, mtime: readTab(reopened.id)?.savedMtimeNs };
    sock.frame({ type: "flush", dirty: false, mtime_ns: "6000000000" });
    const flushed = { version: readTab(reopened.id)?.authorityVersion, mtime: readTab(reopened.id)?.savedMtimeNs };

    expect({ acked, flushed }).toEqual({ acked: base, flushed: base });
  });

  test("a live board with a stroke's push acked as changing the scene and not yet written, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger, and a Cmd+S of its text that the server's session takes and cannot write yet: a flush then heard on the closed tab's socket leaves the reopened tab reading unsaved with that write's save line", async () => {
    filesRoute({ status: 503, body: { error: "the file could not be written", code: "write_unflushed", authority_version: 9 } });
    const { reopened, sock } = await reopenedInsideLinger("acked unwritten");
    expect(setTabContentByPerson(readTab(reopened.id)!, TYPED)).toBe("applied");
    await cmdS(reopened);
    const written = { line: readTab(reopened.id)?.saveError ?? null, unsaved: readTab(reopened.id)?.unresolvedLiveSave === true };
    expect({ line: written.line !== null, unsaved: written.unsaved }, "fixture: the write left the reopened tab unsaved with its line").toEqual({ line: true, unsaved: true });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "6000000000" });

    expect({ line: readTab(reopened.id)?.saveError ?? null, unsaved: readTab(reopened.id)?.unresolvedLiveSave === true }).toEqual(written);
  });

  test("a live board with a stroke's push acked as changing the scene and not yet written, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger, a Cmd+S of its text that the server's session takes and cannot write yet, and a flush heard on the closed tab's socket; past the linger the reopened board takes a session of its own whose first snapshot is clean and holds that text: the tab reads unsaved with that write's save line until then, and after it shows no save line and no unsaved mark", async () => {
    const { reopened, sock } = await reopenedInsideLinger("acked unwritten");
    const written = await unflushedCmdS(reopened);
    sock.frame({ type: "flush", dirty: false, mtime_ns: "6000000000" });
    const closedFlush = lineOf(reopened);
    const own = ownSessionPastLinger(reopened, sock);
    own.frame(echoedSnapshot(own, [], { appState: BLUE }));

    expect({ closedFlush, confirmed: lineOf(reopened) }).toEqual({ closedFlush: written, confirmed: { line: null, unsaved: false } });
  });

  test("a live board with a stroke's push acked as changing the scene and not yet written, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger, and a Cmd+S of its text that the server's session takes and cannot write yet; past the linger the reopened board takes a session of its own whose first snapshot says that text is not written, and that session's flush then says it is: the tab reads unsaved with that write's save line until the flush, and after it shows no save line and no unsaved mark (control)", async () => {
    const { reopened, sock } = await reopenedInsideLinger("acked unwritten");
    const written = await unflushedCmdS(reopened);
    const own = ownSessionPastLinger(reopened, sock);
    own.frame(echoedSnapshot(own, [], { appState: BLUE, dirty: true }));
    const attached = lineOf(reopened);
    own.frame({ type: "flush", dirty: false, mtime_ns: "6000000000" });

    expect({ attached, flushed: lineOf(reopened) }).toEqual({ attached: written, flushed: { line: null, unsaved: false } });
  });

  test.each([
    ["says the file was removed", { type: "removed" }],
    ["refuses a frame as the file was removed", { type: "error", reason: "removed", message: "removed" }],
  ] as const)("a live board with a stroke's push acked as changing the scene and not yet written, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger, and the closed tab's socket %s: the reopened tab is not marked missing and keeps its file time and version", async (_says, frame) => {
    const { reopened, sock } = await reopenedInsideLinger("acked unwritten");
    const kept = { missing: null, mtime: reopened.savedMtimeNs, version: reopened.authorityVersion };
    sock.frame(frame);
    await vi.advanceTimersByTimeAsync(0);
    const t = readTab(reopened.id)!;

    expect({ missing: t.fileMissing, mtime: t.savedMtimeNs, version: t.authorityVersion }).toEqual(kept);
  });

  test("a live board with a stroke's push acked as changing the scene and not yet written, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger, and the closed tab's socket refuses the attach for good while the file is gone: no read of the file is sent for the reopened tab, and it is not marked missing", async () => {
    const reads = vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found"));
    const { reopened, sock } = await reopenedInsideLinger("acked unwritten");
    sock.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
    await vi.advanceTimersByTimeAsync(0);

    expect({ reads: reads.mock.calls.length, missing: readTab(reopened.id)?.fileMissing ?? null }).toEqual({ reads: 0, missing: null });
  });

  test.each([
    ["its text grown past the size a session takes and written to its file before the close", "over size"],
    ["text typed in the reopened tab and a Cmd+S of it still out", "save out"],
  ] as const)("a live board with a stroke's push acked as changing the scene and not yet written, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger with %s, and its canvas asking for a session: it takes none, the closed tab's session goes at once with its socket closed, and a close of the reopened tab protects at once what it protects past the linger", async (_with, arm) => {
    const writes = arm === "save out" ? heldWrites() : null;
    const overSize = drawing(WHITE, "stroke").padEnd(2 * 1024 * 1024 + 1, " ");
    const { reopened, sock } = await reopenedInsideLinger("acked unwritten", arm === "over size" ? overSize : undefined);
    if (writes !== null) {
      expect(setTabContentByPerson(readTab(reopened.id)!, TYPED)).toBe("applied");
      void saveTabByPerson(readTab(reopened.id)!);
      await vi.advanceTimersByTimeAsync(0);
      expect(writes.puts, "fixture: the reopened tab's write is out").toEqual([A]);
    }
    const acquired = acquireSceneSession(readTab(reopened.id)!);
    const atOnce = { takes: acquired !== null, closed: sock.closedByClient, registered: sceneSessionFor(reopened.id) !== undefined, risks: [...riskReasons(readTab(reopened.id)!)] };
    vi.advanceTimersByTime(300);
    const pastLinger = [...riskReasons(readTab(reopened.id)!)];
    writes?.answer();
    await vi.advanceTimersByTimeAsync(0);

    expect(atOnce).toEqual({ takes: false, closed: true, registered: false, risks: pastLinger });
  });

  test.each([
    ["a stroke's push acked as changing the scene and not yet written", "acked unwritten", []],
    ["a stroke's push on the wire", "on the wire", ["unsaved-text"]],
  ] as const)("a live board with %s, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger with no canvas taking a session: a close of the reopened tab protects at once what it protects past the linger, nothing but its own text", async (_with, stroke, own) => {
    const { reopened } = await reopenedInsideLinger(stroke);
    const atOnce = [...riskReasons(readTab(reopened.id)!)];
    vi.advanceTimersByTime(300);
    const pastLinger = [...riskReasons(readTab(reopened.id)!)];

    expect({ atOnce, pastLinger }).toEqual({ atOnce: own, pastLinger: own });
  });

  test("a live board whose socket is lost and not back within the reconnect grace, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger with no canvas taking a session: a Cmd+S of text typed in the reopened tab inside the linger writes it once", async () => {
    const puts = filesRoute({ status: 200, body: { mtime: 5, mtime_ns: "5000000000" } });
    const tab = installBoard();
    const { session, canvas } = outagePausedBoard(tab);
    expect(await closeTabsInPane(PANE, { force: true }), "fixture: the tab closed").toBe(true);
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== tab.tabLifetimeId, lingers: sceneSessionFor(tab.id) === session }, "fixture: the reopened tab is another life, inside the closed one's linger").toEqual({ newLife: true, lingers: true });
    expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
    await cmdS(reopened);

    expect({ puts, lingers: sceneSessionFor(tab.id) === session }).toEqual({ puts: [A], lingers: true });
  });

  test("a live board whose Cmd+S the server could not write and whose classic write then failed, its session degraded with its socket still open and holding red picked on the board, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger with no canvas taking a session: a Cmd+S of text typed in the reopened tab inside the linger writes it once, and through the linger's end no scene socket is dialed and no push is sent", async () => {
    const puts = firstWriteFails();
    const tab = installBoard();
    const { session, canvas } = await degradedWithSocketUp(tab);
    expect(puts, "fixture: the closed tab's classic write went out and failed").toEqual([A]);
    expect(await closeTabsInPane(PANE, { force: true }), "fixture: the tab closed").toBe(true);
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== tab.tabLifetimeId, lingers: sceneSessionFor(tab.id) === session }, "fixture: the reopened tab is another life, inside the closed one's linger").toEqual({ newLife: true, lingers: true });
    const dials = sceneSockets.length;
    const pushes = sceneSockets.flatMap((s) => s.frames("push")).length;
    expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
    await cmdS(reopened);
    // A socket the save dialed is greeted with its first snapshot, which is when a session offers what it claims.
    for (const sock of sceneSockets.slice(dials)) {
      sock.open();
      sock.hello();
      sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    }
    vi.advanceTimersByTime(300);

    expect({ writes: puts.slice(1), dialed: sceneSockets.length - dials, pushed: sceneSockets.flatMap((s) => s.frames("push")).slice(pushes).map((f) => f.appState ?? null) }).toEqual({ writes: [A], dialed: 0, pushed: [] });
  });

  test("a live board with a stroke's push acked as changing the scene and not yet written, all its pane's tabs closed at once, its canvas left to the release's linger, then reopened inside the linger with no canvas taking a session: the reopened tab does not read as holding a change its file lacks, at once or past the linger", async () => {
    const { reopened } = await reopenedInsideLinger("acked unwritten");
    const atOnce = isDocUnflushed(reopened.id);
    vi.advanceTimersByTime(300);

    expect({ atOnce, pastLinger: isDocUnflushed(reopened.id) }).toEqual({ atOnce: false, pastLinger: false });
  });

  test("a live board with a stroke's push acked as changing the scene and not yet written, its canvas let go with the release's linger as the tab moves to another pane, before it is remounted there: a close of the tab protects that push, and the tab reads as holding a change its file lacks (control)", () => {
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    readTab(tab.id)!.content = drawing(WHITE, "stroke");
    sock.frame({ type: "push-ok", changed: true, version: 2 });
    const other = splitPane(PANE, "row");
    expect(other, "fixture: a second pane").not.toBeNull();
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    moveTab(PANE, tab.id, other!);
    expect(sceneSessionFor(tab.id), "fixture: the session lingers").toBe(session);

    expect({ protects: riskReasons(readTab(tab.id)!).includes("scene-own-push-unflushed"), unflushed: isDocUnflushed(tab.id) }).toEqual({ protects: true, unflushed: true });
  });

  test("a live board whose socket is lost and not back within the reconnect grace, its canvas let go with the release's linger as the tab moves to another pane, before it is remounted there: a Cmd+S of text typed in the tab writes nothing (control)", async () => {
    const puts = filesRoute({ status: 200, body: { mtime: 5, mtime_ns: "5000000000" } });
    const tab = installBoard();
    const { session, canvas } = outagePausedBoard(tab);
    const other = splitPane(PANE, "row");
    expect(other, "fixture: a second pane").not.toBeNull();
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    moveTab(PANE, tab.id, other!);
    expect(sceneSessionFor(tab.id), "fixture: the session lingers").toBe(session);
    expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
    await cmdS(tab);

    expect(puts).toEqual([]);
  });

  test("a live board with a stroke's push on the wire leaves for Source with no close: while its socket waits for that push's answer a close of the tab protects it, and the push's ack there stamps the tab with the version it gives (control)", () => {
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    readTab(tab.id)!.content = drawing(WHITE, "stroke");
    session.unbindCanvas(canvas);
    toSource(tab);
    const waits = riskReasons(readTab(tab.id)!).includes("scene-released-answer-wait");
    sock.frame({ type: "push-ok", changed: true, version: 7 });

    expect({ waits, version: readTab(tab.id)?.authorityVersion }).toEqual({ waits: true, version: 7 });
  });

  test("a live board with a stroke's push on the wire leaves for Source with no close, and no answer comes within the bound of the wait for it: the tab shows the unconfirmed push line and reads unsaved, and a Cmd+S of text typed in Source writes nothing (control)", async () => {
    const puts = filesRoute({ status: 200, body: { mtime: 5, mtime_ns: "5000000000" } });
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    canvas.pending = [sceneElement("stroke")];
    canvas.flushPendingLocal();
    readTab(tab.id)!.content = drawing(WHITE, "stroke");
    session.unbindCanvas(canvas);
    toSource(tab);
    vi.advanceTimersByTime(4_500);
    expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
    await cmdS(tab);

    expect({ line: readTab(tab.id)?.saveError ?? null, unsaved: readTab(tab.id)?.unresolvedLiveSave === true, puts }).toEqual({ line: UNRESOLVED_LIVE_PUSH_REASON, unsaved: true, puts: [] });
  });
});

describe("a live board whose socket's first snapshot is held, closed with its session left to the release's linger and reopened inside it, while the watcher says its file was removed", () => {
  afterEach(() => forgetFileChecksForTests());

  /// Where the board's socket stands as the tab closes: greeted on the board's first attach, or greeted again after its first socket was lost.
  type Greeted = "first attach" | "reconnect";

  /// Move time on until a socket is dialed after the ones there are now, and hand it back.
  function nextDial(): FakeSceneSocket {
    const dials = sceneSockets.length;
    for (let waited = 0; sceneSockets.length === dials && waited < 30_000; waited += 50) vi.advanceTimersByTime(50);
    expect(sceneSockets.length, "fixture: the board dials again").toBe(dials + 1);
    return lastSceneSocket();
  }

  /// A live board whose socket is greeted as `greeted` says and holds its first snapshot; every tab of its pane closed at once, its host tearing the board down with the release's linger, and the tab reopened under its id inside that linger, where nothing takes a session for it: the reopened tab as the layout holds it, and the closed tab's socket.
  async function reopenedWithSnapshotHeld(greeted: Greeted): Promise<{ reopened: FileTab; sock: FakeSceneSocket }> {
    const tab = installBoard();
    const life = tab.tabLifetimeId;
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    let sock = lastSceneSocket();
    sock.open();
    sock.hello();
    if (greeted === "reconnect") {
      sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
      sock.closeFromServer(1006);
      sock = nextDial();
      sock.open();
      sock.hello();
    }
    expect(await closeTabsInPane(PANE, { force: true }), "fixture: the tab closed").toBe(true);
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== life, lingers: sceneSessionFor(tab.id) === session, socketKept: !sock.closedByClient }, "fixture: the reopened tab is another life, inside the closed one's linger").toEqual({ newLife: true, lingers: true, socketKept: true });
    return { reopened, sock };
  }

  /// The watcher says the file of `tab` was removed, where every read of the file answers 404 and a search finds it nowhere: the paths read.
  function removedFromDisk(tab: FileTab): string[] {
    const reads = fileReads({ fails: new ApiError(404, "not found") });
    vi.spyOn(api, "search").mockResolvedValue([]);
    scheduleMissingFileCheck(tab.id, A);
    return reads.paths;
  }

  /// What the tab shows of its file: whether it holds text a check has not answered for, and whether it is missing its file.
  const fileOf = (tab: FileTab) => ({ unchecked: holdsUncheckedFileText(readTab(tab.id)!), missing: readTab(tab.id)?.fileMissing != null });

  test.each([
    ["on its first attach", "first attach"],
    ["again after its first socket was lost", "reconnect"],
  ] as const)("a live board greeted %s with that socket's first snapshot held, all its pane's tabs closed at once, its canvas left to the release's linger and reopened inside it, the watcher then saying the file was removed: the closed tab's late first snapshot leaves the reopened tab's check standing, which reads the file and marks the tab missing", async (_greeted, greeted) => {
    const { reopened, sock } = await reopenedWithSnapshotHeld(greeted);
    const reads = removedFromDisk(reopened);
    const heard = fileOf(reopened);
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    const snapshot = fileOf(reopened);
    await vi.advanceTimersByTimeAsync(4_000);

    expect({ heard, snapshot, reads, end: fileOf(reopened) }).toEqual({ heard: { unchecked: true, missing: false }, snapshot: { unchecked: true, missing: false }, reads: [A], end: { unchecked: false, missing: true } });
  });

  test("a live board greeted on its first attach with that socket's first snapshot held, all its pane's tabs closed at once, its canvas left to the release's linger and reopened inside it, the watcher then saying the file was removed, and no snapshot heard on the closed tab's socket: the reopened tab's check reads the file and marks the tab missing (control)", async () => {
    const { reopened } = await reopenedWithSnapshotHeld("first attach");
    const reads = removedFromDisk(reopened);
    const heard = fileOf(reopened);
    await vi.advanceTimersByTimeAsync(4_000);

    expect({ heard, reads, end: fileOf(reopened) }).toEqual({ heard: { unchecked: true, missing: false }, reads: [A], end: { unchecked: false, missing: true } });
  });

  test("a live board greeted on its first attach with that socket's first snapshot held, the watcher saying the file was removed while it connects, then that snapshot echoed: nothing is read, the tab's text is held unchecked only until the snapshot, and it is not marked missing (control)", async () => {
    const tab = installBoard();
    bindFakeCanvas(acquireSceneSession(tab)!);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    const reads = removedFromDisk(tab);
    const heard = fileOf(tab);
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    const snapshot = fileOf(tab);
    await vi.advanceTimersByTimeAsync(4_000);

    expect({ heard, snapshot, reads, end: fileOf(tab) }).toEqual({ heard: { unchecked: true, missing: false }, snapshot: { unchecked: false, missing: false }, reads: [], end: { unchecked: false, missing: false } });
  });

});

describe("a live board that kept the watcher's word that its file was removed, closed with its session left to the release's linger", () => {
  afterEach(() => forgetFileChecksForTests());

  /// What the tab shows of its file: whether it holds text a check has not answered for, and whether it is missing its file.
  const fileOf = (tab: FileTab) => ({ unchecked: holdsUncheckedFileText(readTab(tab.id)!), missing: readTab(tab.id)?.fileMissing != null });

  /// A live board, its first snapshot echoed, then the watcher saying its file was removed, which its attached session keeps, where every read of the file answers as `file` says (404 for gone) and a search finds it nowhere; every tab of its pane closed at once and its host tearing the board down with the release's linger: the closed tab, its session, its socket, and the paths read.
  async function closedHoldingRemoval(file: "gone" | "there"): Promise<{ tab: FileTab; session: SceneSession; sock: FakeSceneSocket; reads: string[] }> {
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    const reads = fileReads(file === "gone" ? { fails: new ApiError(404, "not found") } : {});
    vi.spyOn(api, "search").mockResolvedValue([]);
    scheduleMissingFileCheck(tab.id, A);
    expect({ ...fileOf(tab), reads: [...reads.paths] }, "fixture: the attached board keeps the word, and nothing is read").toEqual({ unchecked: true, missing: false, reads: [] });
    expect(await closeTabsInPane(PANE, { force: true }), "fixture: the tab closed").toBe(true);
    session.unbindCanvas(canvas);
    releaseSceneSession(tab.id);
    return { tab, session, sock, reads: reads.paths };
  }

  /// A peer window's cursor heard on the closed tab's socket while its session lingers: the board's peers change and nothing else of its state.
  function peerJoins(session: SceneSession, sock: FakeSceneSocket): void {
    sock.frame({ type: "cursor", id: 7, w: "w-peer", x: 1, y: 2 });
    expect({ peers: session.peers(), lingers: sceneSessionFor(session.tabId) === session, socketKept: !sock.closedByClient }, "fixture: a peer window joined the closed tab's board inside its linger").toEqual({ peers: 1, lingers: true, socketKept: true });
  }

  test.each([
    ["answers 404 and marks the tab missing", "gone", { unchecked: false, missing: true }],
    ["finds the file and leaves the tab's text checked", "there", { unchecked: false, missing: false }],
  ] as const)("a live board that kept the watcher's word that its file was removed, all its pane's tabs closed at once, its canvas left to the release's linger and reopened inside it, where nothing takes a session for it: as the closed tab's session ends with the linger, the reopened tab's check reads the file, its text held unchecked until the read, which %s (control)", async (_ends, file, end) => {
    const { tab, session, reads } = await closedHoldingRemoval(file);
    const life = tab.tabLifetimeId;
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== life, lingers: sceneSessionFor(tab.id) === session }, "fixture: the reopened tab is another life, inside the closed one's linger").toEqual({ newLife: true, lingers: true });
    const atReopen = fileOf(reopened);
    vi.advanceTimersByTime(300);
    const pastLinger = { ...fileOf(reopened), session: sceneSessionFor(tab.id) !== undefined, reads: [...reads] };
    await vi.advanceTimersByTimeAsync(4_000);

    expect({ atReopen, pastLinger, reads, end: fileOf(reopened) }).toEqual({ atReopen: { unchecked: true, missing: false }, pastLinger: { unchecked: true, missing: false, session: false, reads: [] }, reads: [A], end });
  });

  test("a live board that kept the watcher's word that its file was removed, all its pane's tabs closed at once and its canvas left to the release's linger, then reopened from the recently closed tabs once the linger is over: the reopened tab holds no text a check has not answered for, a close of it protects nothing, and nothing reads the file (control)", async () => {
    const { tab, reads } = await closedHoldingRemoval("gone");
    vi.advanceTimersByTime(300);
    expect(sceneSessionFor(tab.id), "fixture: the closed tab's session ended with its linger").toBeUndefined();
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    const atReopen = { ...fileOf(reopened), risks: [...riskReasons(readTab(tab.id)!)] };
    await vi.advanceTimersByTimeAsync(4_000);

    expect({ atReopen, reads, end: fileOf(reopened) }).toEqual({ atReopen: { unchecked: false, missing: false, risks: [] }, reads: [], end: { unchecked: false, missing: false } });
  });

  test("a live board that kept the watcher's word that its file was removed, all its pane's tabs closed at once and its canvas left to the release's linger, a peer window then joining the board on the closed tab's socket, and the tab reopened inside the linger, where nothing takes a session for it: as the closed tab's session ends with the linger, the reopened tab's check reads the file, its text held unchecked until the read, which answers 404 and marks the tab missing (control)", async () => {
    const { tab, session, sock, reads } = await closedHoldingRemoval("gone");
    const life = tab.tabLifetimeId;
    peerJoins(session, sock);
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== life, lingers: sceneSessionFor(tab.id) === session }, "fixture: the reopened tab is another life, inside the closed one's linger").toEqual({ newLife: true, lingers: true });
    const atReopen = fileOf(reopened);
    vi.advanceTimersByTime(300);
    const pastLinger = { ...fileOf(reopened), session: sceneSessionFor(tab.id) !== undefined, reads: [...reads] };
    await vi.advanceTimersByTimeAsync(4_000);

    expect({ atReopen, pastLinger, reads, end: fileOf(reopened) }).toEqual({ atReopen: { unchecked: true, missing: false }, pastLinger: { unchecked: true, missing: false, session: false, reads: [] }, reads: [A], end: { unchecked: false, missing: true } });
  });

  test("a live board that kept the watcher's word that its file was removed, all its pane's tabs closed at once and its canvas left to the release's linger, then reopened inside it, where nothing takes a session for it, and a peer window joining the board on the closed tab's socket: the reopened tab's check reads the file before the linger is over, and marks the tab missing", async () => {
    const { tab, session, sock, reads } = await closedHoldingRemoval("gone");
    const life = tab.tabLifetimeId;
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== life, lingers: sceneSessionFor(tab.id) === session }, "fixture: the reopened tab is another life, inside the closed one's linger").toEqual({ newLife: true, lingers: true });
    peerJoins(session, sock);
    const joined = fileOf(reopened);
    await vi.advanceTimersByTimeAsync(200);
    const insideLinger = { lingers: sceneSessionFor(tab.id) === session, reads: [...reads] };
    await vi.advanceTimersByTimeAsync(4_000);

    expect({ joined, insideLinger, reads, end: fileOf(reopened) }).toEqual({ joined: { unchecked: true, missing: false }, insideLinger: { lingers: true, reads: [A] }, reads: [A], end: { unchecked: false, missing: true } });
  });

  test("a live board that kept the watcher's word that its file was removed, all its pane's tabs closed at once and its canvas left to the release's linger, the server then letting its scene session go as a storage reset does, which turns the closed tab's board off while no tab holds the id, and the tab reopened inside the linger, where nothing takes a session for it: as the closed tab's session ends with the linger, the reopened tab's check reads the file, its text held unchecked until the read, which answers 404 and marks the tab missing", async () => {
    const { tab, session, sock, reads } = await closedHoldingRemoval("gone");
    const life = tab.tabLifetimeId;
    sock.frame({ type: "closed", reason: "reset" });
    expect({ state: tab.doc?.state, socketClosed: sock.closedByClient, lingers: sceneSessionFor(tab.id) === session }, "fixture: the closed tab's board turned off inside its linger, its socket let go").toEqual({ state: "off", socketClosed: true, lingers: true });
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== life, lingers: sceneSessionFor(tab.id) === session }, "fixture: the reopened tab is another life, inside the closed one's linger").toEqual({ newLife: true, lingers: true });
    const atReopen = fileOf(reopened);
    vi.advanceTimersByTime(300);
    const pastLinger = { ...fileOf(reopened), session: sceneSessionFor(tab.id) !== undefined, reads: [...reads] };
    await vi.advanceTimersByTimeAsync(4_000);

    expect({ atReopen, pastLinger, reads, end: fileOf(reopened) }).toEqual({ atReopen: { unchecked: true, missing: false }, pastLinger: { unchecked: true, missing: false, session: false, reads: [] }, reads: [A], end: { unchecked: false, missing: true } });
  });
});

describe("a board left for Source, closed and reopened while a save of the closed tab's text is out", () => {
  /// The server's session took a write and cannot write the file yet, naming the version it holds the text at.
  const UNFLUSHED: WriteAnswer = { status: 503, body: { error: "the file could not be written", code: "write_unflushed", authority_version: 9 } };

  /// The same refusal in the same words, naming no version.
  const UNFLUSHED_UNNAMED: WriteAnswer = { status: 503, body: { error: "the file could not be written", code: "write_unflushed" } };

  /// The files route as fetch reaches it: the first write held until failed by hand, and each later one answered by the next of `later`. How many writes went out, and the hand that fails the held one.
  function firstWriteHeld(later: WriteAnswer[]): { sent(): number; failFirst(): void } {
    let sent = 0;
    let fail: () => void = () => {};
    setFetchImpl(async (_input, init) => {
      if (init?.method !== "PUT") return new Response("{}", { status: 200 });
      sent += 1;
      const json = (answer: WriteAnswer) => new Response(JSON.stringify(answer.body), { status: answer.status, headers: { "content-type": "application/json" } });
      if (sent === 1) return new Promise<Response>((answer) => { fail = () => answer(json({ status: 500, body: { error: "disk on fire" } })); });
      return json(later[sent - 2]!);
    });
    return { sent: () => sent, failFirst: () => fail() };
  }

  /// The tab's save line, and whether it reads unsaved.
  const lineOf = (tab: FileTab) => ({ line: readTab(tab.id)?.saveError ?? null, unsaved: readTab(tab.id)?.unresolvedLiveSave === true });

  /// A live board left for Source with text typed there, a close of its pane that asks first saving that text, whose write is held; every tab of the pane then closed at once and the tab reopened under its id, where other text is typed and a Cmd+S of it is taken by the server's session that cannot write it yet. The writes after the held one are answered by `later`, the first of them being that Cmd+S's. The reopened tab as the layout holds it, what it shows after that Cmd+S, and the hand that fails the closed tab's save.
  async function reopenedOverUnflushedWrite(later: WriteAnswer[]): Promise<{ reopened: FileTab; written: { line: string | null; unsaved: boolean }; failClosedSave(): Promise<void> }> {
    const route = firstWriteHeld(later);
    const tab = installBoard();
    bindFakeCanvas(acquireSceneSession(tab)!);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [], { appState: WHITE }));
    toSource(tab);
    expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
    const consent = confirmPaneClose(PANE);
    await vi.advanceTimersByTimeAsync(0);
    expect(route.sent(), "fixture: the close's save of the typed text is out").toBe(1);
    expect(await closeTabsInPane(PANE, { force: true }), "fixture: the tab closed").toBe(true);
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect(reopened.tabLifetimeId !== tab.tabLifetimeId, "fixture: the reopened tab is another life").toBe(true);
    expect(setTabContentByPerson(readTab(tab.id)!, drawing(RED))).toBe("applied");
    await cmdS(reopened);
    const written = lineOf(reopened);
    expect({ sent: route.sent(), line: written.line !== null, unsaved: written.unsaved }, "fixture: the reopened tab's write left it unsaved with its line").toEqual({ sent: 2, line: true, unsaved: true });
    const failClosedSave = async () => {
      route.failFirst();
      await vi.advanceTimersByTimeAsync(0);
      expect(await consent, "fixture: the close's question is given for neither life").toBe(false);
    };
    return { reopened, written, failClosedSave };
  }

  /// The reopened board back on its canvas takes a session of its own, a board bound to it, whose socket opens and is greeted: the socket.
  function ownSessionOnCanvas(reopened: FileTab): FakeSceneSocket {
    readTab(reopened.id)!.mode = "canvas";
    sceneBoardBack(readTab(reopened.id)!);
    const session = acquireSceneSession(readTab(reopened.id)!);
    expect(session, "fixture: the reopened board takes a session").not.toBeNull();
    bindFakeCanvas(session!);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    return sock;
  }

  test("a live board left for Source with text typed, a close of its pane that asks first saving that text, then all its pane's tabs closed at once and the tab reopened, whose Cmd+S of other text the server's session takes and cannot write yet; the closed tab's save then fails, and the reopened board back on its canvas takes a session of its own whose first snapshot says that text is not written and whose flush then says it is: the tab reads unsaved with that write's save line until the flush, and after it shows no save line and no unsaved mark", async () => {
    const { reopened, written, failClosedSave } = await reopenedOverUnflushedWrite([UNFLUSHED]);
    await failClosedSave();
    const closedFailed = lineOf(reopened);
    const own = ownSessionOnCanvas(reopened);
    own.frame(echoedSnapshot(own, [], { appState: RED, dirty: true }));
    const attached = lineOf(reopened);
    own.frame({ type: "flush", dirty: false, mtime_ns: "6000000000" });

    expect({ closedFailed, attached, flushed: lineOf(reopened) }).toEqual({ closedFailed: written, attached: written, flushed: { line: null, unsaved: false } });
  });

  test("a live board left for Source with text typed, a close of its pane that asks first saving that text, then all its pane's tabs closed at once and the tab reopened, whose Cmd+S of other text the server's session takes and cannot write yet, and whose Cmd+S of more text is then refused in the same words naming no version, that text then put back to the text written; the closed tab's save then fails, and the reopened board back on its canvas takes a session of its own whose first snapshot says that text is not written and whose flush then says it is: after the flush the tab keeps the later refusal's line and reads saved (control)", async () => {
    const { reopened, written, failClosedSave } = await reopenedOverUnflushedWrite([UNFLUSHED, UNFLUSHED_UNNAMED]);
    expect(setTabContentByPerson(readTab(reopened.id)!, drawing(RED, "more"))).toBe("applied");
    await cmdS(reopened);
    const refused = lineOf(reopened);
    expect(setTabContentByPerson(readTab(reopened.id)!, drawing(RED))).toBe("applied");
    await failClosedSave();
    const own = ownSessionOnCanvas(reopened);
    own.frame(echoedSnapshot(own, [], { appState: RED, dirty: true }));
    own.frame({ type: "flush", dirty: false, mtime_ns: "6000000000" });

    expect({ refused, flushed: lineOf(reopened) }).toEqual({ refused: written, flushed: { line: written.line, unsaved: false } });
  });
});

describe("a board that follows a move of its file, closed and reopened", () => {
  const B = "moved/a.excalidraw";

  /// Move time on until a socket is dialed after the ones there are now, and hand it back.
  function nextDial(): FakeSceneSocket {
    const dials = sceneSockets.length;
    for (let waited = 0; sceneSockets.length === dials && waited < 30_000; waited += 50) vi.advanceTimersByTime(50);
    expect(sceneSockets.length).toBe(dials + 1);
    return lastSceneSocket();
  }

  /// A move's intent id, 32 lowercase hex.
  const intent = (n: number) => n.toString(16).padStart(32, "0");

  /// A scene `moved` as a server that takes a board's opt-in sends it.
  const moved = (from: string, to: string, client: string | null, id: string, done: boolean) => ({ type: "moved", from, to, client, intent_id: id, done });

  /// A board at A taken live, its first snapshot echoed, then told its file is moving to B, and its lookup of A dialed with its id and greeted: the session, its board, the first socket's id and the lookup.
  function following(tab: FileTab): { session: SceneSession; canvas: FakeCanvas; client: string | null; lookup: FakeSceneSocket } {
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [sceneElement("there")]));
    const client = sock.query().get("client");
    sock.frame(moved(A, B, client, intent(1), false));
    const lookup = nextDial();
    expect({ path: lookup.query().get("path"), client: lookup.query().get("client"), resume: lookup.query().get("resume") }, "fixture: the board looks its file up at A with its id").toEqual({ path: A, client, resume: "1" });
    lookup.open();
    lookup.hello();
    return { session, canvas, client, lookup };
  }

  /// The tab closed and reopened under its id: the reopened tab as the layout holds it.
  async function closeAndReopen(tab: FileTab): Promise<FileTab> {
    const life = tab.tabLifetimeId;
    await closeTab(PANE, tab.id, { force: true });
    expect(reopenClosedTab(), "fixture: the tab reopens").toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const reopened = readTab(tab.id)!;
    expect({ newLife: reopened.tabLifetimeId !== life, loading: reopened.loading }, "fixture: the reopened tab is another life, done loading").toEqual({ newLife: true, loading: false });
    return reopened;
  }

  /// The tab's save line, and whether it reads unsaved.
  const lineOf = (tab: FileTab) => ({ line: readTab(tab.id)?.saveError ?? null, unsaved: readTab(tab.id)?.unresolvedLiveSave === true });

  test("a board that follows a move of its file, a stroke drawn and the Cmd+S held by the follow with its line saying why, closed and reopened: the reopened tab shows no save line, and shows none once its new session attaches, while a stroke's push is out, or once that stroke is flushed", async () => {
    const puts = filesRoute({ status: 200, body: { mtime: 5, mtime_ns: "5000000000" } });
    const tab = installBoard();
    const { canvas } = following(tab);
    canvas.pending = [sceneElement("stroke", 2)];
    readTab(tab.id)!.content = drawing(WHITE, "stroke");
    await cmdS(tab);
    expect({ line: readTab(tab.id)?.saveError != null, puts }, "fixture: the follow held the Cmd+S and its line says why").toEqual({ line: true, puts: [] });
    const reopened = await closeAndReopen(tab);
    const atReopen = lineOf(reopened);
    const live = acquireSceneSession(readTab(tab.id)!);
    expect(live, "fixture: the reopened board takes a session").not.toBeNull();
    const board = bindFakeCanvas(live!);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [sceneElement("there")]));
    const attached = lineOf(reopened);
    board.pending = [sceneElement("after", 3)];
    board.flushPendingLocal();
    expect(sock.frames("push").length, "fixture: the stroke's push is out").toBe(1);
    const strokeOut = lineOf(reopened);
    sock.frame({ type: "push-ok", changed: true, version: 1 });
    sock.frame({ type: "flush", dirty: false, mtime_ns: "5000000000" });

    const none = { line: null, unsaved: false };
    expect({ atReopen, attached, strokeOut, flushed: lineOf(reopened) }).toEqual({ atReopen: none, attached: none, strokeOut: none, flushed: none });
  });

  test("a board that follows a move of its file from Source, text typed there and its lookup finding the file gone from A, an autosave held with the line saying the file is gone, closed and reopened: the reopened tab is still missing its file and keeps that line (control)", async () => {
    const puts = filesRoute({ status: 200, body: { mtime: 5, mtime_ns: "5000000000" } });
    const tab = installBoard();
    const { session, canvas, client } = following(tab);
    expect(client, "fixture: the board opted in with an id").not.toBeNull();
    session.unbindCanvas(canvas);
    toSource(tab);
    expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
    const lookup = nextDial();
    lookup.open();
    lookup.hello();
    lookup.frame(echoedSnapshot(lookup, [sceneElement("there")], { mtime_ns: null }));
    vi.advanceTimersByTime(1_000);
    lookup.frame({ type: "removed" });
    await vi.advanceTimersByTimeAsync(0);
    scheduleAutosave(PANE, tab.id);
    await vi.advanceTimersByTimeAsync(1_000);
    const gone = readTab(tab.id)?.saveError ?? null;
    expect({ missing: readTab(tab.id)?.fileMissing != null, line: gone !== null, puts }, "fixture: the tab is missing its file and its autosave is held with a line").toEqual({ missing: true, line: true, puts: [] });
    const reopened = await closeAndReopen(tab);

    expect({ missing: reopened.fileMissing != null, line: lineOf(reopened).line }).toEqual({ missing: true, line: gone });
  });
});
