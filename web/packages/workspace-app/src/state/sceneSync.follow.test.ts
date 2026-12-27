// @vitest-environment jsdom
//
// A board that hears its file moved follows the move on its own session: a move still on its way has the board look up the old path with its id and resume=1, a move answered at Done as a dial's first answer has it probe the destination with the same query, and nothing goes out on any of those sockets before a snapshot echoes the id. A snapshot at the old path says the file is there; one at the destination moves the session and its tab there in one turn, keeping the session object and every claim, and offers only what the authority lacks. Any word that proves neither stops the board. A legacy board never follows. Run as a peer window, on fake time.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { flushSync, untrack } from "svelte";
// @ts-expect-error Svelte publishes no type for the effect its rune transform compiles to.
import { effect_root, user_effect } from "svelte/internal/client";
import { WS_RECONNECT_BACKOFF_MAX_MS } from "../api/transport";
import {
  bindFakeCanvas,
  boardTab,
  echoedSnapshot,
  installSceneSockets,
  lastSceneSocket,
  removeSceneSockets,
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
  sceneSessionFor,
  type SceneSession,
  type WireElement,
} from "./sceneSync.svelte";
import { renamesFollowed, type FileTab } from "./tabs.svelte";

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
