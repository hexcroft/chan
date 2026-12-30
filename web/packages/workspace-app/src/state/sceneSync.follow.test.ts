// @vitest-environment jsdom
//
// A board that hears its file moved follows the move on its own session: a move still on its way has the board look up the old path with its id and resume=1, a move answered at Done as a dial's first answer has it probe the destination with the same query, and nothing goes out on any of those sockets before a snapshot echoes the id. A snapshot at the old path says the file is there; one at the destination moves the session and its tab there in one turn, keeping the session object and every claim, and offers only what the authority lacks. Any word that proves neither stops the board. A legacy board never follows. While the board follows, and once it stopped, no classic write of its tab's text goes out, with its session or with none (in Source, across a remount). Run as a peer window, on fake time.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { flushSync, untrack } from "svelte";
// @ts-expect-error Svelte publishes no type for the effect its rune transform compiles to.
import { effect_root, user_effect } from "svelte/internal/client";
import { api } from "../api/client";
import { WS_RECONNECT_BACKOFF_MAX_MS } from "../api/transport";
import {
  bindFakeCanvas,
  boardTab,
  echoedSnapshot,
  installSceneSockets,
  lastSceneSocket,
  removeSceneSockets,
  SCENE_BUFFER,
  sceneElement,
  sceneSnapshot,
  sceneSockets,
  type FakeCanvas,
  type FakeSceneSocket,
} from "../__tests__/sceneSockets";
import { readTab, resetLayout } from "../__tests__/tabs";
import {
  acquireSceneSession,
  isSceneSyncEligible,
  releaseSceneSession,
  resetSceneSyncForTests,
  sceneBoardBack,
  sceneBoardLeft,
  sceneSessionFor,
  SCENE_FALLBACK_SETTLE_MS,
  SCENE_FLUSH_TIMEOUT_MS,
  SCENE_SNAPSHOT_TIMEOUT_MS,
  type SceneSession,
  type WireElement,
} from "./sceneSync.svelte";
import { renamesFollowed, saveTab, scheduleAutosave, type FileTab } from "./tabs.svelte";

const PANE = "pane-board-follow";
const A = "boards/a.excalidraw";
const B = "moved/a.excalidraw";
const MINE = { viewBackgroundColor: "#111111" };

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.scenesync", "1");
  installSceneSockets();
  vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(() => {
  resetSceneSyncForTests();
  removeSceneSockets();
  resetLayout([]);
  vi.restoreAllMocks();
  vi.useRealTimers();
  localStorage.clear();
});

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

/// A board at A taken live on its first socket, which opted in with an id of its own and whose first snapshot echoed it.
function liveBoard(tab: FileTab, session = acquireSceneSession(tab)!): { session: SceneSession; canvas: FakeCanvas; sock: FakeSceneSocket; client: string | null } {
  const canvas = bindFakeCanvas(session);
  const sock = lastSceneSocket();
  expect({ path: dialOf(sock).path, move: dialOf(sock).move, minted: dialOf(sock).client !== null }).toEqual({ path: A, move: "1", minted: true });
  sock.open();
  sock.hello();
  sock.frame(echoedSnapshot(sock, [sceneElement("there")]));
  return { session, canvas, sock, client: dialOf(sock).client };
}

/// The live board hears the move on its way, and the old path's lookup it dials, checked, is greeted.
function lookingUp(tab: FileTab) {
  const live = liveBoard(tab);
  live.sock.frame(moved(A, B, live.client, intent(1), false));
  live.sock.closeFromServer(1000);
  const lookup = greetedFollowDial(nextDial(), A, live.client);
  return { ...live, lookup };
}

/// The lookup answers that the file moved to `to` at Done, and the probe of `to` it dials, checked, is greeted.
function probing(tab: FileTab, to = B) {
  const at = lookingUp(tab);
  at.lookup.frame(moved(A, to, at.client, intent(1), true));
  at.lookup.closeFromServer(1000);
  const probe = greetedFollowDial(nextDial(), to, at.client);
  return { ...at, probe };
}

const ids = (frame: Record<string, unknown>) => (frame.elements as WireElement[]).map((el) => el.id);

/// What a person reads of the tab's save: whether it reads unsaved and whether a line says why.
const saveLine = (tab: FileTab) => ({ unsaved: readTab(tab.id)?.unresolvedLiveSave === true, line: readTab(tab.id)?.saveError != null });

describe("a board that hears its file moved", () => {
  test("a move still on its way, then the server's close: the board looks up the old path with its id and resume=1, and sends nothing there while it holds a stroke and an appState key of its own", () => {
    const tab = installBoard();
    const { session, canvas, sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    sock.closeFromServer(1000);
    canvas.pending = [sceneElement("stroke", 2)];
    canvas.pendingAppState = MINE;
    canvas.flushPendingLocal();
    const lookup = greetedFollowDial(nextDial(), A, client);
    vi.advanceTimersByTime(1_000);

    expect({ sent: lookup.sent, claim: session.closeReading().appStateClaim, pending: canvas.pending.map((el) => el.id) })
      .toEqual({ sent: [], claim: true, pending: ["stroke"] });
  });

  test("the lookup's first answer, a move at Done to another path: the board probes that path with the same id and resume=1 and sends nothing there, and the tab stays where it was", () => {
    const tab = installBoard();
    const { lookup, client, canvas } = lookingUp(tab);
    lookup.frame(moved(A, B, client, intent(1), true));
    lookup.closeFromServer(1000);
    canvas.pending = [sceneElement("stroke", 2)];
    const probe = greetedFollowDial(nextDial(), B, client);
    vi.advanceTimersByTime(1_000);

    expect({ sent: probe.sent, path: readTab(tab.id)?.path, renames: renamesFollowed(tab.id) }).toEqual({ sent: [], path: A, renames: 0 });
  });

  test("the probe's snapshot, echoed at the destination, moves the tab there with one rename on the same session, which the tab's host keeps as it acquires for the new path, dialing nothing more past the release's linger", () => {
    const tab = installBoard();
    // The tab's host, as the editor runs it: a session while the tab is eligible, released with the linger when it runs again.
    let hosted: SceneSession | null = null;
    const stop = effect_root(() => {
      user_effect(() => {
        const eligible = isSceneSyncEligible(tab);
        untrack(() => {
          hosted = eligible ? acquireSceneSession(tab) : null;
          if (!eligible) releaseSceneSession(tab.id, { immediate: true, untilAnswered: tab.mode !== "canvas" && !tab.loading });
        });
        return () =>
          untrack(() => {
            hosted = null;
            releaseSceneSession(tab.id);
          });
      });
    });
    flushSync();
    const session = hosted!;
    const { client } = liveBoard(tab, session);
    lastSceneSocket().frame(moved(A, B, client, intent(1), false));
    const lookup = greetedFollowDial(nextDial(), A, client);
    lookup.frame(moved(A, B, client, intent(1), true));
    const probe = greetedFollowDial(nextDial(), B, client);
    probe.frame(echoedSnapshot(probe, [sceneElement("there")]));
    flushSync();
    vi.advanceTimersByTime(1_000);
    const read = { path: readTab(tab.id)?.path, renames: renamesFollowed(tab.id), same: sceneSessionFor(tab.id) === session, hosted: hosted === session,
      dials: sceneSockets.length, state: readTab(tab.id)?.doc?.state };
    stop();

    expect(read).toEqual({ path: B, renames: 1, same: true, hosted: true, dials: 3, state: "attached" });
  });

  test("an element the destination's snapshot holds at the same version and an appState key it holds at the same value are not offered there, and what it lacks goes in one push after the echo", () => {
    const tab = installBoard();
    const { canvas, probe } = probing(tab);
    canvas.pending = [sceneElement("held", 2), sceneElement("lacking", 2)];
    canvas.pendingAppState = MINE;
    canvas.flushPendingLocal();
    const beforeEcho = sceneSockets.flatMap((s) => s.frames("push")).length;
    probe.frame(echoedSnapshot(probe, [sceneElement("held", 2)], { appState: MINE }));
    const pushes = probe.frames("push");

    expect({ beforeEcho, pushes: pushes.length, elements: pushes.map(ids), appState: pushes.map((p) => "appState" in p) })
      .toEqual({ beforeEcho: 0, pushes: 1, elements: [["lacking"]], appState: [false] });
  });

  test("the lookup answered by a snapshot echoed at the old path, naming the file's time: the board stays there with no rename and dials no destination, and its pending stroke goes out on that socket", () => {
    const tab = installBoard();
    const { canvas, lookup } = lookingUp(tab);
    canvas.pending = [sceneElement("stroke", 2)];
    lookup.frame(echoedSnapshot(lookup, [sceneElement("there")], { mtime_ns: "5000000000" }));
    vi.advanceTimersByTime(30_000);

    expect({ path: readTab(tab.id)?.path, renames: renamesFollowed(tab.id), atB: sceneSockets.filter((s) => dialOf(s).path === B).length,
      pushes: lookup.frames("push").map(ids), dials: sceneSockets.length, state: readTab(tab.id)?.doc?.state })
      .toEqual({ path: A, renames: 0, atB: 0, pushes: [["stroke"]], dials: 2, state: "attached" });
  });

  test("a push on the wire when the move on its way lands, which the destination's snapshot lacks, goes in one push there after the echo and in none on the lookup or the probe before it", () => {
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke", 2)];
    canvas.flushPendingLocal();
    sock.frame(moved(A, B, client, intent(1), false));
    const lookup = greetedFollowDial(nextDial(), A, client);
    lookup.frame(moved(A, B, client, intent(1), true));
    const probe = greetedFollowDial(nextDial(), B, client);
    vi.advanceTimersByTime(1_000);
    const beforeEcho = [lookup.frames("push").length, probe.frames("push").length];
    probe.frame(echoedSnapshot(probe, [sceneElement("there")]));

    expect({ onWire: sock.frames("push").map(ids), beforeEcho, after: probe.frames("push").map(ids) })
      .toEqual({ onWire: [["stroke"]], beforeEcho: [0, 0], after: [["stroke"]] });
  });
});

describe("a board whose follow cannot prove where its file is", () => {
  /// The board's follow stopped: nothing dialed again past the longest backoff, the tab where it was, unsaved with its line.
  function stopped(tab: FileTab) {
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);
    return { dialed: sceneSockets.length - dials, path: readTab(tab.id)?.path, ...saveLine(tab) };
  }
  const STOPPED = { dialed: 0, path: A, unsaved: true, line: true };

  test("a ninth move answered at Done stops the board", () => {
    const tab = installBoard();
    const { lookup, client } = lookingUp(tab);
    const path = (n: number) => (n === 0 ? A : `moved/hop-${n}.excalidraw`);
    let sock = lookup;
    for (let n = 1; n <= 8; n++) {
      sock.frame(moved(path(n - 1), path(n), client, intent(n), true));
      sock = greetedFollowDial(nextDial(), path(n), client);
    }
    sock.frame(moved(path(8), path(9), client, intent(9), true));

    expect(stopped(tab)).toEqual(STOPPED);
  });

  test("a move back to the old path under the intent already answered stops the board", () => {
    const tab = installBoard();
    const { probe, client } = probing(tab);
    probe.frame(moved(B, A, client, intent(1), true));

    expect(stopped(tab)).toEqual(STOPPED);
  });

  test.each([
    ["names another board's id", (client: string | null) => moved(A, B, `${client}-other`, intent(1), true)],
    ["names another path than the lookup dialed", (client: string | null) => moved("boards/other.excalidraw", B, client, intent(1), true)],
    ["says the move is still on its way as the lookup's first answer", (client: string | null) => moved(A, B, client, intent(1), false)],
  ] as const)("a lookup's first answer that %s stops the board", (_case, frame) => {
    const tab = installBoard();
    const { lookup, client } = lookingUp(tab);
    lookup.frame(frame(client));

    expect(stopped(tab)).toEqual(STOPPED);
  });
});

describe("a board that followed its file", () => {
  test("a move frame on the lookup's socket after the board moved changes nothing: the tab stays at the destination with one rename, on the same session, with nothing dialed and no stop", () => {
    const tab = installBoard();
    const { session, lookup, probe, client } = probing(tab);
    probe.frame(echoedSnapshot(probe, [sceneElement("there")]));
    lookup.frame(moved(A, B, client, intent(1), true));
    lookup.frame(moved(A, "elsewhere/a.excalidraw", client, intent(2), false));
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);

    expect({ path: readTab(tab.id)?.path, renames: renamesFollowed(tab.id), same: sceneSessionFor(tab.id) === session, dials: sceneSockets.length,
      state: readTab(tab.id)?.doc?.state, ...saveLine(tab) })
      .toEqual({ path: B, renames: 1, same: true, dials: 3, state: "attached", unsaved: false, line: false });
  });
});

describe("a legacy board", () => {
  test("a move frame on the socket of a board that runs as a legacy board, naming the id its first dial carried, is not followed: the socket stays, a stroke goes out on it, and the next dial is a legacy one at the same path (control)", () => {
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    const client = dialOf(sock).client;
    sock.open();
    sock.hello();
    // A work-free first open that hears no echo runs as a legacy board.
    sock.frame(sceneSnapshot([sceneElement("there")], { path: A }));
    sock.frame(moved(A, B, client, intent(1), false));
    canvas.pending = [sceneElement("stroke", 2)];
    canvas.flushPendingLocal();
    const afterFrame = { closed: sock.closedByClient, pushes: sock.frames("push").map(ids), dials: sceneSockets.length };
    sock.closeFromServer(1006);
    const next = nextDial();

    expect({ afterFrame, next: dialOf(next), path: readTab(tab.id)?.path })
      .toEqual({ afterFrame: { closed: false, pushes: [["stroke"]], dials: 1 }, next: { path: A, move: null, client: null, resume: null }, path: A });
  });
});

/// The tab's text with a stroke of the person's that the board mirrored into it and has not offered.
const EDITED = JSON.stringify({ type: "excalidraw", version: 2, source: "test", elements: [sceneElement("stroke", 2)], appState: {}, files: {} });

/// Every classic write of the tab's text, answered as written.
const spyWrites = () => vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });

/// The board holds a stroke it has not offered, which its tab's text carries: the tab reads unsaved, and nothing of it is on the wire.
function drawn(tab: FileTab, canvas: FakeCanvas): void {
  canvas.pending = [sceneElement("stroke", 2)];
  readTab(tab.id)!.content = EDITED;
}

/// A Cmd+S of the tab as the layout holds it, waited on past a save's flush and its settle wait.
async function cmdS(tab: FileTab): Promise<void> {
  const saving = saveTab(readTab(tab.id)!);
  await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);
  await saving;
}

/// An autosave of the tab come due.
async function autosave(tab: FileTab): Promise<void> {
  scheduleAutosave(PANE, tab.id);
  await vi.advanceTimersByTimeAsync(1_000);
}

/// The dials made since `from`, each as its query reads.
const dialsSince = (from: number) => sceneSockets.slice(from).map(dialOf);

describe("a board's classic writes while it follows a move or stopped", () => {
  test("a lookup that says hello and no snapshot within the snapshot bound leaves the board's Cmd+S with no write", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { canvas, client } = lookingUp(tab);
    drawn(tab, canvas);
    await vi.advanceTimersByTimeAsync(SCENE_SNAPSHOT_TIMEOUT_MS + 1);
    const state = readTab(tab.id)?.doc?.state;
    await cmdS(tab);

    expect({ state, dials: dialsSince(1), writes: write.mock.calls.length }).toEqual({ state: "degraded", dials: [followDial(A, client)], writes: 0 });
  });

  test("a follow whose lookups fail past the reconnect grace, with the next lookup open and greeted when Cmd+S asks, writes nothing", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    for (let failed = 0; failed < 2; failed++) {
      const lookup = nextDial();
      expect(dialOf(lookup)).toEqual(followDial(A, client));
      lookup.closeFromServer(1006);
    }
    greetedFollowDial(nextDial(), A, client);
    drawn(tab, canvas);
    const state = readTab(tab.id)?.doc?.state;
    await cmdS(tab);

    expect({ state, dials: dialsSince(1), writes: write.mock.calls.length })
      .toEqual({ state: "degraded", dials: [followDial(A, client), followDial(A, client), followDial(A, client)], writes: 0 });
  });

  test.each([
    ["follows a move", "follow"],
    ["was refused as unverified", "move-unverified"],
    ["was refused its id as in use", "client-id-in-use"],
  ] as const)("a board that %s writes nothing for a Cmd+S or an autosave past a save's flush and settle waits", async (_case, held) => {
    const write = spyWrites();
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    if (held === "follow") {
      sock.frame(moved(A, B, client, intent(1), false));
      greetedFollowDial(nextDial(), A, client);
    } else {
      sock.frame({ type: "error", reason: held, message: held });
      sock.closeFromServer(1008);
    }
    drawn(tab, canvas);
    await cmdS(tab);
    await autosave(tab);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);

    expect({ dials: dialsSince(1).every((d) => d.client === client && d.resume === "1" && d.move === "1"), lookups: dialsSince(1).length > 0,
      writes: write.mock.calls.length })
      .toEqual({ dials: true, lookups: held === "follow", writes: 0 });
  });

  test("a save in its settle wait, its flush timed out, writes nothing when its push's ack and a move on its way land in one turn", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke", 2)];
    canvas.flushPendingLocal();
    readTab(tab.id)!.content = EDITED;
    const saving = saveTab(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 1);
    const waiting = { pushes: sock.frames("push").length, writes: write.mock.calls.length };
    sock.frame({ type: "push-ok", version: 1, changed: true });
    sock.frame(moved(A, B, client, intent(1), false));
    await vi.advanceTimersByTimeAsync(SCENE_FALLBACK_SETTLE_MS + 1);
    await saving;

    expect({ waiting, dials: dialsSince(1).every((d) => d.client === client && d.resume === "1"), writes: write.mock.calls.length })
      .toEqual({ waiting: { pushes: 1, writes: 0 }, dials: true, writes: 0 });
  });
});

describe("a board that follows a move or stopped, without its session", () => {
  /// The board leaves for Source as its host lets it go: at once, its socket kept only for a push's answer.
  function toSource(tab: FileTab): void {
    sceneBoardLeft(readTab(tab.id)!);
    readTab(tab.id)!.mode = "source";
    releaseSceneSession(tab.id, { immediate: true, untilAnswered: true });
  }

  /// The board's canvas remounts: its host lets the session go with the linger, which runs out.
  async function remounting(tab: FileTab): Promise<void> {
    releaseSceneSession(tab.id);
    await vi.advanceTimersByTimeAsync(300);
  }

  /// The board is back on its canvas, from Source or a remount, and its host takes a session for it with a board bound.
  function backOnCanvas(tab: FileTab): { session: SceneSession; canvas: FakeCanvas } {
    if (readTab(tab.id)!.mode !== "canvas") {
      readTab(tab.id)!.mode = "canvas";
      sceneBoardBack(readTab(tab.id)!);
    }
    const session = acquireSceneSession(readTab(tab.id)!)!;
    return { session, canvas: bindFakeCanvas(session) };
  }

  /// A live board with an appState key picked and a stroke drawn while a move on its way holds it.
  function hinted(tab: FileTab) {
    const live = liveBoard(tab);
    live.sock.frame(moved(A, B, live.client, intent(1), false));
    live.canvas.pendingAppState = MINE;
    live.canvas.flushPendingLocal();
    drawn(tab, live.canvas);
    return live;
  }

  /// The pushes on `sock` that carry the picked appState key.
  const claimPushes = (sock: FakeSceneSocket) => sock.frames("push").filter((p) => (p.appState as Record<string, unknown> | undefined)?.viewBackgroundColor === MINE.viewBackgroundColor).length;

  test("a switch to Source while a move is on its way: no write from Source, and back on the canvas the lookup carries the same id with resume=1 at the old path, a Cmd+S there writes nothing, and once the lookup proves the file there the picked key goes out once", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { client } = hinted(tab);
    toSource(tab);
    await cmdS(tab);
    await autosave(tab);
    const fromSource = write.mock.calls.length;
    backOnCanvas(tab);
    const lookup = lastSceneSocket();
    expect(dialsSince(1).every((d) => d.path === A && d.move === "1" && d.client === client && d.resume === "1")).toBe(true);
    lookup.open();
    lookup.hello();
    await cmdS(tab);
    const fromBoard = write.mock.calls.length - fromSource;
    lookup.frame(echoedSnapshot(lookup, [sceneElement("there")]));

    expect({ fromSource, fromBoard, claim: claimPushes(lookup), path: readTab(tab.id)?.path }).toEqual({ fromSource: 0, fromBoard: 0, claim: 1, path: A });
  });

  test("a remount while a move is on its way, an autosave coming due after the release's linger ran out: no write, and the remounted board's lookup carries the same id with resume=1, a Cmd+S there writes nothing, and once the lookup proves the file there the picked key goes out once", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { client } = hinted(tab);
    scheduleAutosave(PANE, tab.id);
    await remounting(tab);
    await vi.advanceTimersByTimeAsync(1_000);
    const inGap = write.mock.calls.length;
    backOnCanvas(tab);
    const lookup = lastSceneSocket();
    expect(dialsSince(1).every((d) => d.path === A && d.move === "1" && d.client === client && d.resume === "1")).toBe(true);
    lookup.open();
    lookup.hello();
    await cmdS(tab);
    const fromBoard = write.mock.calls.length - inGap;
    lookup.frame(echoedSnapshot(lookup, [sceneElement("there")]));

    expect({ inGap, fromBoard, claim: claimPushes(lookup), path: readTab(tab.id)?.path }).toEqual({ inGap: 0, fromBoard: 0, claim: 1, path: A });
  });

  test.each([
    ["a move on its way", "hint"],
    ["a refusal as unverified", "stop"],
  ] as const)("%s landing while a Cmd+S waits on its flush leaves the tab with no write, ever", async (_case, lands) => {
    const write = spyWrites();
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    drawn(tab, canvas);
    const saving = saveTab(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    // The flush offered the stroke, and its ack leaves the file behind the scene: the flush waits on.
    const offered = sock.frames("push").length;
    sock.frame({ type: "push-ok", version: 1, changed: true });
    if (lands === "hint") {
      sock.frame(moved(A, B, client, intent(1), false));
    } else {
      sock.frame({ type: "error", reason: "move-unverified", message: "move-unverified" });
      sock.closeFromServer(1008);
    }
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);
    await saving;
    await autosave(tab);
    await vi.advanceTimersByTimeAsync(60_000);

    expect({ offered, dials: dialsSince(1).every((d) => d.client === client && d.resume === "1"), writes: write.mock.calls.length })
      .toEqual({ offered: 1, dials: true, writes: 0 });
  });

  test.each([
    ["a switch to Source", "source"],
    ["a remount", "remount"],
  ] as const)("%s while the board is stopped as unverified: no write, the board taken again dials nothing, and the tab keeps its text, unsaved with its line", async (_case, away) => {
    const write = spyWrites();
    const tab = installBoard();
    const { canvas, sock } = liveBoard(tab);
    drawn(tab, canvas);
    sock.frame({ type: "error", reason: "move-unverified", message: "move-unverified" });
    sock.closeFromServer(1008);
    if (away === "source") toSource(tab);
    else await remounting(tab);
    await cmdS(tab);
    await autosave(tab);
    const dials = sceneSockets.length;
    backOnCanvas(tab);
    await vi.advanceTimersByTimeAsync(WS_RECONNECT_BACKOFF_MAX_MS * 2);
    await cmdS(tab);

    expect({ writes: write.mock.calls.length, dialed: sceneSockets.length - dials, content: readTab(tab.id)?.content, ...saveLine(tab) })
      .toEqual({ writes: 0, dialed: 0, content: EDITED, unsaved: true, line: true });
  });
});

describe("a board's picked key while its follow passes to the record", () => {
  /// The authority's appState as a peer left it.
  const THEIRS = { viewBackgroundColor: "#eeeeee", gridModeEnabled: true };

  /// The person picks the key on the board during the lookup: no push can leave with it before the echo, so it is this window's claim.
  function pickDuringLookup(session: SceneSession, canvas: FakeCanvas): void {
    canvas.pendingAppState = MINE;
    canvas.flushPendingLocal();
    expect(session.closeReading().appStateClaim, "fixture: the key is claimed").toBe(true);
  }

  /// The lookup's socket answers with an error for good and is closed.
  function refusedForGood(sock: FakeSceneSocket, reason: string): void {
    sock.frame({ type: "error", reason, message: reason });
    sock.closeFromServer(1008);
  }

  /// The host takes a session for the tab where it is now, with a board bound, and that session's socket, checked as a follow's dial at `path`, is greeted and answered by a snapshot echoed with the peer's appState: what went out on it and what the board was handed.
  function takenAt(tab: FileTab, path: string, client: string | null) {
    const session = acquireSceneSession(readTab(tab.id)!);
    expect(session, "fixture: the board takes a session").not.toBeNull();
    const canvas = bindFakeCanvas(session!);
    const sock = greetedFollowDial(lastSceneSocket(), path, client);
    sock.frame(echoedSnapshot(sock, [sceneElement("there")], { appState: THEIRS }));
    return { pushed: sock.frames("push").map((f) => f.appState), handed: canvas.snapshots.at(-1)?.appState };
  }

  test("a key picked during the lookup stays claimed when the lookup is refused and the read of the old path says nothing", async () => {
    const tab = installBoard();
    const { session, canvas, lookup } = lookingUp(tab);
    const read = vi.spyOn(api, "read").mockRejectedValue(new Error("network"));
    pickDuringLookup(session, canvas);
    refusedForGood(lookup, "attach-failed");
    await vi.advanceTimersByTimeAsync(0);

    expect({ read: read.mock.calls.map((c) => c[0]), claim: session.closeReading().appStateClaim }).toEqual({ read: [A], claim: true });
  });

  test("a key picked during the lookup stays claimed when the lookup's socket is lost instead (control)", async () => {
    const tab = installBoard();
    const { session, canvas, lookup, client } = lookingUp(tab);
    pickDuringLookup(session, canvas);
    lookup.closeFromServer(1006);
    await vi.advanceTimersByTimeAsync(0);
    const next = nextDial();

    expect({ next: dialOf(next), claim: session.closeReading().appStateClaim }).toEqual({ next: followDial(A, client), claim: true });
  });

  test("a key picked during the lookup, refused with the old path there, then the record proves the move: the session taken at the destination pushes the key over the peer's appState", async () => {
    const tab = installBoard();
    const { session, canvas, lookup, client } = lookingUp(tab);
    const read = vi.spyOn(api, "read").mockResolvedValue({ path: A, content: SCENE_BUFFER, mtime: 1, mtime_ns: "1000000000" } as Awaited<ReturnType<typeof api.read>>);
    pickDuringLookup(session, canvas);
    refusedForGood(lookup, "attach-failed");
    await vi.advanceTimersByTimeAsync(0);
    expect(read.mock.calls.map((c) => c[0]), "fixture: the record reads the old path").toEqual([A]);
    const recordLookup = greetedFollowDial(nextDial(), A, client);
    recordLookup.frame(moved(A, B, client, intent(1), true));
    const probe = greetedFollowDial(nextDial(), B, client);
    probe.frame(echoedSnapshot(probe, [sceneElement("there")]));
    expect(readTab(tab.id)?.path, "fixture: the record's probe moves the tab").toBe(B);

    expect(takenAt(tab, B, client)).toEqual({ pushed: [{ ...THEIRS, ...MINE }], handed: { ...THEIRS, ...MINE } });
  });

  test("a key picked during the lookup stays claimed when the lookup refuses the board for good as too large, through the record's own lookup refusing it the same way, and the session the board takes again holds it", async () => {
    const tab = installBoard();
    const { session, canvas, lookup, client } = lookingUp(tab);
    pickDuringLookup(session, canvas);
    refusedForGood(lookup, "doc-too-large");
    const handedOver = session.closeReading().appStateClaim;
    const recordLookup = greetedFollowDial(nextDial(), A, client);
    refusedForGood(recordLookup, "doc-too-large");
    const recordStopped = session.closeReading().appStateClaim;
    sceneBoardLeft(readTab(tab.id)!);
    readTab(tab.id)!.mode = "source";
    releaseSceneSession(tab.id, { immediate: true, untilAnswered: true });
    readTab(tab.id)!.mode = "canvas";
    sceneBoardBack(readTab(tab.id)!);
    const again = acquireSceneSession(readTab(tab.id)!);
    expect(again !== null && again !== session, "fixture: the board takes another session").toBe(true);

    expect({ handedOver, recordStopped, again: again?.closeReading().appStateClaim }).toEqual({ handedOver: true, recordStopped: true, again: true });
  });
});

describe("a board that hears a move on its way before its first snapshot is taken", () => {
  /// A board at A taken live whose first socket is open and greeted, with no snapshot yet: its canvas, that socket and the id it dialed with.
  function greetedBoard(tab: FileTab): { canvas: FakeCanvas; sock: FakeSceneSocket; client: string | null } {
    const session = acquireSceneSession(tab)!;
    const canvas = bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    return { canvas, sock, client: dialOf(sock).client };
  }

  test("a move on its way heard while an echoed first snapshot with no file time waits for the removal: the board looks the old path up with the same id and resume=1, is not stopped, and neither takes nor sends anything of the held snapshot", () => {
    const tab = installBoard();
    const { canvas, sock, client } = greetedBoard(tab);
    const tokens = () => ({ version: readTab(tab.id)?.authorityVersion ?? null, mtimeNs: readTab(tab.id)?.savedMtimeNs ?? null });
    const before = tokens();
    sock.frame(echoedSnapshot(sock, [sceneElement("held")], { mtime_ns: null }));
    sock.frame(moved(A, B, client, intent(1), false));
    vi.advanceTimersByTime(SCENE_FLUSH_TIMEOUT_MS + 1);

    expect({ dials: sceneSockets.slice(1).map(dialOf), handed: canvas.snapshots.length, sent: sock.sent, tokens: tokens(), ...saveLine(tab) })
      .toEqual({ dials: [followDial(A, client)], handed: 0, sent: [], tokens: before, unsaved: false, line: false });
  });

  test("a move on its way heard while the lookup's echoed first snapshot with no file time waits, the board's follow of a move already running: the board looks the old path up again with the same id and resume=1, is not stopped, and neither takes nor sends anything of the held snapshot", () => {
    const tab = installBoard();
    const { canvas, client, lookup } = lookingUp(tab);
    const tokens = () => ({ version: readTab(tab.id)?.authorityVersion ?? null, mtimeNs: readTab(tab.id)?.savedMtimeNs ?? null });
    const before = tokens();
    const handed = canvas.snapshots.length;
    lookup.frame(echoedSnapshot(lookup, [sceneElement("held")], { mtime_ns: null }));
    lookup.frame(moved(A, B, client, intent(1), false));
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(SCENE_FLUSH_TIMEOUT_MS + 1);

    expect({ dials: sceneSockets.slice(dials).map(dialOf), handed: canvas.snapshots.length - handed, sent: lookup.sent, tokens: tokens(), ...saveLine(tab) })
      .toEqual({ dials: [followDial(A, client)], handed: 0, sent: [], tokens: before, unsaved: false, line: false });
  });

  test("a move on its way heard after the hello and before any snapshot stops the board (control)", () => {
    const tab = installBoard();
    const { sock, client } = greetedBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);

    expect({ dialed: sceneSockets.length - 1, path: readTab(tab.id)?.path, ...saveLine(tab) }).toEqual({ dialed: 0, path: A, unsaved: true, line: true });
  });
});
