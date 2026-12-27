// @vitest-environment jsdom
//
// A board that follows a move of its file and has no live session (it left for Source, or its session stopped retrying) finishes the follow on its tab life's record: one socket of the record's own, dialed with the board's id and resume=1 at the follow's phase, that sends nothing at all and reads the server's answers by the board's rules. A snapshot that proves the file at the destination moves the tab there in one turn, one that proves it at the old path ends the follow there, and either way the text the tab holds unsaved is then written once, at that address, with the file time the tab held. Until then every classic write of the tab is held, and its save line says why. A session the life takes meanwhile takes the follow over, and the record's socket closes first. Run as a peer window, on fake time.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { api } from "../api/client";
import { setSocketFactory, WS_RECONNECT_BACKOFF_MAX_MS } from "../api/transport";
import {
  bindFakeCanvas,
  boardTab,
  echoedSnapshot,
  FakeSceneSocket,
  installSceneSockets,
  lastSceneSocket,
  removeSceneSockets,
  sceneElement,
  sceneSockets,
  type FakeCanvas,
} from "../__tests__/sceneSockets";
import { readTab, resetLayout } from "../__tests__/tabs";
import {
  acquireSceneSession,
  releaseSceneSession,
  resetSceneSyncForTests,
  sceneBoardBack,
  sceneBoardLeft,
  SCENE_FALLBACK_SETTLE_MS,
  SCENE_FLUSH_TIMEOUT_MS,
  type SceneSession,
} from "./sceneSync.svelte";
import { rekeyTabsForRename, renamesFollowed, saveTab, scheduleAutosave, setTabContentByPerson, type FileTab } from "./tabs.svelte";

const PANE = "pane-record-follow";
const A = "boards/a.excalidraw";
const B = "moved/a.excalidraw";
const C = "renamed/a.excalidraw";

/// The text typed in Source: a drawing that parses, with an element the board never offered.
const TYPED = JSON.stringify({ type: "excalidraw", version: 2, source: "test", elements: [sceneElement("typed", 3)], appState: {}, files: {} });

/// The tab's text with a stroke of the person's that the board mirrored into it and has not offered.
const DRAWN = JSON.stringify({ type: "excalidraw", version: 2, source: "test", elements: [sceneElement("stroke", 2)], appState: {}, files: {} });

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
function liveBoard(tab: FileTab): { session: SceneSession; canvas: FakeCanvas; sock: FakeSceneSocket; client: string | null } {
  const session = acquireSceneSession(tab)!;
  const canvas = bindFakeCanvas(session);
  const sock = lastSceneSocket();
  expect({ path: dialOf(sock).path, move: dialOf(sock).move, minted: dialOf(sock).client !== null }).toEqual({ path: A, move: "1", minted: true });
  sock.open();
  sock.hello();
  sock.frame(echoedSnapshot(sock, [sceneElement("there")]));
  return { session, canvas, sock, client: dialOf(sock).client };
}

/// The board leaves for Source as its host lets it go: at once, its socket kept only for a push's answer.
function toSource(tab: FileTab): void {
  sceneBoardLeft(readTab(tab.id)!);
  readTab(tab.id)!.mode = "source";
  releaseSceneSession(tab.id, { immediate: true, untilAnswered: true });
}

/// The person types in Source, and the autosave that typing arms.
function typeInSource(tab: FileTab): void {
  expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
  scheduleAutosave(PANE, tab.id);
}

/// The board is back on its canvas from Source, and its host asks for a session for it: null where it takes none.
function backOnCanvas(tab: FileTab): SceneSession | null {
  readTab(tab.id)!.mode = "canvas";
  sceneBoardBack(readTab(tab.id)!);
  return acquireSceneSession(readTab(tab.id)!);
}

/// Every classic write of the tab's text, answered as written.
const spyWrites = () => vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });

/// Each write made: the path it went to, the text it carried and the file time it named.
const writesOf = (write: ReturnType<typeof spyWrites>) => write.mock.calls.map((c) => ({ path: c[0], text: c[1], token: c[2] }));

/// Whether the tab's save line says something.
const lineShows = (tab: FileTab) => readTab(tab.id)?.saveError != null;

/// The board holds a stroke it has not offered, which its tab's text carries.
function drawn(tab: FileTab, canvas: FakeCanvas): void {
  canvas.pending = [sceneElement("stroke", 2)];
  readTab(tab.id)!.content = DRAWN;
}

/// An autosave of the tab come due.
async function autosave(tab: FileTab): Promise<void> {
  scheduleAutosave(PANE, tab.id);
  await vi.advanceTimersByTimeAsync(1_000);
}

/// The frames sent on every socket, by socket.
const sentBySocket = () => sceneSockets.map((s) => s.sent.length);

describe("a board that follows a move with no live session", () => {
  test("text typed in Source after a move on its way, with no return to the canvas: the record looks up the old path, probes the destination its lookup names, and on the destination's echoed snapshot moves the tab there with one rename; the text is then written once there, naming the file time the tab held, with nothing written before and nothing sent on any socket; back on the canvas the board dials the destination with the same id", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    const token = readTab(tab.id)!.savedMtimeNs;
    sock.frame(moved(A, B, client, intent(1), false));
    const sentAtHint = sentBySocket();
    toSource(tab);
    typeInSource(tab);
    const lookup = greetedFollowDial(nextDial(), A, client);
    await vi.advanceTimersByTimeAsync(1_000);
    const heldLine = lineShows(tab);
    lookup.frame(moved(A, B, client, intent(1), true));
    const probe = greetedFollowDial(nextDial(), B, client);
    const beforeProof = write.mock.calls.length;
    probe.frame(echoedSnapshot(probe, [sceneElement("there")]));
    const atProof = { path: readTab(tab.id)?.path, renames: renamesFollowed(tab.id), writes: write.mock.calls.length };
    await vi.advanceTimersByTimeAsync(1_000);
    const sent = sentBySocket().map((n, i) => n - (sentAtHint[i] ?? 0));
    const after = { writes: writesOf(write), line: lineShows(tab) };
    backOnCanvas(tab);

    expect({ heldLine, beforeProof, atProof, sent, after, back: dialOf(lastSceneSocket()) }).toEqual({
      heldLine: true,
      beforeProof: 0,
      atProof: { path: B, renames: 1, writes: 0 },
      sent: [0, 0, 0],
      after: { writes: [{ path: B, text: TYPED, token }], line: false },
      back: followDial(B, client),
    });
  });

  test("text typed in Source after a move on its way, the record's lookup answered by a snapshot echoed at the old path with its file time: the tab stays there with no rename, and the text is written once there after that snapshot, with nothing written before", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    const token = readTab(tab.id)!.savedMtimeNs;
    sock.frame(moved(A, B, client, intent(1), false));
    toSource(tab);
    typeInSource(tab);
    const lookup = greetedFollowDial(nextDial(), A, client);
    await vi.advanceTimersByTimeAsync(1_000);
    const beforeProof = write.mock.calls.length;
    lookup.frame(echoedSnapshot(lookup, [sceneElement("there")]));
    await vi.advanceTimersByTimeAsync(1_000);
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);

    expect({ beforeProof, path: readTab(tab.id)?.path, renames: renamesFollowed(tab.id), writes: writesOf(write), dials: sceneSockets.length, closed: lookup.closedByClient })
      .toEqual({ beforeProof: 0, path: A, renames: 0, writes: [{ path: A, text: TYPED, token }], dials: 2, closed: true });
  });

  test.each([
    ["lookup", "lookup", A],
    ["probe", "probe", B],
  ] as const)("back on the canvas while the record's %s is out: the record's socket is closed before the session's is made, the session dials the same address with the same id, and its echoed snapshot ends the follow", (_case, phase, target) => {
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    // At each dial, how many sockets that carry the board's id are still open.
    const openWithId: number[] = [];
    setSocketFactory((url) => {
      openWithId.push(sceneSockets.filter((s) => s.query().get("client") === client && !s.closedByClient && s.readyState !== 3).length);
      return new FakeSceneSocket(url) as unknown as WebSocket;
    });
    sock.frame(moved(A, B, client, intent(1), false));
    toSource(tab);
    let out = greetedFollowDial(nextDial(), A, client);
    if (phase === "probe") {
      out.frame(moved(A, B, client, intent(1), true));
      out = greetedFollowDial(nextDial(), B, client);
    }
    backOnCanvas(tab);
    const taken = lastSceneSocket();
    const atTake = { openAtDial: openWithId[openWithId.length - 1], recordClosed: out.closedByClient, dial: dialOf(taken) };
    taken.open();
    taken.hello();
    taken.frame(echoedSnapshot(taken, [sceneElement("there")]));
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);

    expect({ atTake, path: readTab(tab.id)?.path, renames: renamesFollowed(tab.id), dialed: sceneSockets.length - dials, state: readTab(tab.id)?.doc?.state })
      .toEqual({ atTake: { openAtDial: 0, recordClosed: true, dial: followDial(target, client) }, path: target, renames: phase === "probe" ? 1 : 0, dialed: 0, state: "attached" });
  });

  test("the record's socket sends nothing: not for a replace's challenge, not after a peer's pointer, not at the snapshot that ends the follow", () => {
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    toSource(tab);
    const lookup = greetedFollowDial(nextDial(), A, client);
    lookup.frame({ type: "retry-push", replace: "replace-1" });
    lookup.frame({ type: "cursor", id: 7, w: "w-peer", x: 1, y: 2 });
    vi.advanceTimersByTime(1_000);
    const open = !lookup.closedByClient;
    lookup.frame(echoedSnapshot(lookup, [sceneElement("there")]));

    expect({ open, sent: lookup.sent, closed: lookup.closedByClient }).toEqual({ open: true, sent: [], closed: true });
  });

  test("text typed in Source, then back on the canvas before the follow ends: the board takes no session, the record's lookup and probe prove the move, the text is written once at the destination, and only then does the board take a session, dialing the destination with the same id", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    toSource(tab);
    typeInSource(tab);
    const lookup = greetedFollowDial(nextDial(), A, client);
    const refused = backOnCanvas(tab);
    await vi.advanceTimersByTimeAsync(1_000);
    const held = { writes: write.mock.calls.length, line: lineShows(tab) };
    lookup.frame(moved(A, B, client, intent(1), true));
    const probe = greetedFollowDial(nextDial(), B, client);
    probe.frame(echoedSnapshot(probe, [sceneElement("there")]));
    await vi.advanceTimersByTimeAsync(1_000);
    const writes = writesOf(write).map((w) => ({ path: w.path, text: w.text }));
    const session = acquireSceneSession(readTab(tab.id)!);

    expect({ refused, held, writes, taken: session !== null, dial: dialOf(lastSceneSocket()) }).toEqual({
      refused: null,
      held: { writes: 0, line: true },
      writes: [{ path: B, text: TYPED }],
      taken: true,
      dial: followDial(B, client),
    });
  });

  test("a rename the page follows while the record's lookup is out ends the follow's hold: the text typed in Source is written once at the new path when its autosave comes due, and the record dials nothing more", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    toSource(tab);
    typeInSource(tab);
    const lookup = greetedFollowDial(nextDial(), A, client);
    await vi.advanceTimersByTimeAsync(1_000);
    const held = write.mock.calls.length;
    rekeyTabsForRename(A, C);
    await autosave(tab);
    const written = writesOf(write).map((w) => ({ path: w.path, text: w.text }));
    lookup.frame(moved(A, B, client, intent(1), true));
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ held, written, closed: lookup.closedByClient, dialed: sceneSockets.length - dials, writes: write.mock.calls.length, path: readTab(tab.id)?.path })
      .toEqual({ held: 0, written: [{ path: C, text: TYPED }], closed: true, dialed: 0, writes: 1, path: C });
  });
});

describe("a board whose session stops retrying while it follows a move", () => {
  test.each([
    ["the server's closed, its record proving the move", { type: "closed", reason: "shutdown" }, "move"],
    ["a refusal for good, its record proving the file at the old path", { type: "error", reason: "doc-too-large", message: "doc-too-large" }, "there"],
  ] as const)("%s: the record's own socket takes the follow, the drawn text is held with its line until the proof, then written once at the proved address", async (_case, frame, proves) => {
    const write = spyWrites();
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    const lookup = greetedFollowDial(nextDial(), A, client);
    drawn(tab, canvas);
    lookup.frame(frame);
    lookup.closeFromServer(1000);
    const own = greetedFollowDial(nextDial(), A, client);
    await autosave(tab);
    const held = { writes: write.mock.calls.length, line: lineShows(tab) };
    if (proves === "move") {
      own.frame(moved(A, B, client, intent(1), true));
      const probe = greetedFollowDial(nextDial(), B, client);
      probe.frame(echoedSnapshot(probe, [sceneElement("there")]));
    } else {
      own.frame(echoedSnapshot(own, [sceneElement("there")]));
    }
    await vi.advanceTimersByTimeAsync(1_000);
    const at = proves === "move" ? B : A;

    expect({ held, writes: writesOf(write).map((w) => ({ path: w.path, text: w.text })), path: readTab(tab.id)?.path, line: lineShows(tab) })
      .toEqual({ held: { writes: 0, line: true }, writes: [{ path: at, text: DRAWN }], path: at, line: false });
  });
});

describe("a board's save while it follows a move", () => {
  test("a Cmd+S on a live board while it follows a move writes nothing and says why on its save line at once, before any flush wait", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    greetedFollowDial(nextDial(), A, client);
    drawn(tab, canvas);
    const saving = saveTab(readTab(tab.id)!);
    await vi.advanceTimersByTimeAsync(0);
    const atOnce = lineShows(tab);
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);
    await saving;

    expect({ atOnce, after: lineShows(tab), writes: write.mock.calls.length }).toEqual({ atOnce: true, after: true, writes: 0 });
  });

  test("a move heard on the socket a release kept for its push's answer: the record follows it, and the text typed in Source is written once, at the destination its lookup and probe prove", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke", 2)];
    canvas.flushPendingLocal();
    expect(sock.frames("push").length, "fixture: a push of the board's is on the wire").toBe(1);
    toSource(tab);
    expect(sock.closedByClient, "fixture: the socket stays for the push's answer").toBe(false);
    typeInSource(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    const kept = { closed: sock.closedByClient };
    const lookup = greetedFollowDial(nextDial(), A, client);
    await vi.advanceTimersByTimeAsync(1_000);
    lookup.frame(moved(A, B, client, intent(1), true));
    const probe = greetedFollowDial(nextDial(), B, client);
    const beforeProof = write.mock.calls.length;
    probe.frame(echoedSnapshot(probe, [sceneElement("there")]));
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ kept, beforeProof, writes: writesOf(write).map((w) => ({ path: w.path, text: w.text })), path: readTab(tab.id)?.path })
      .toEqual({ kept: { closed: true }, beforeProof: 0, writes: [{ path: B, text: TYPED }], path: B });
  });
});
