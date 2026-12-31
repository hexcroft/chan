// @vitest-environment jsdom
//
// A board that follows a move of its file and has no live session (it left for Source, or its session stopped retrying) finishes the follow on its tab life's record: one socket of the record's own, dialed with the board's id and resume=1 at the follow's phase, that sends nothing at all and reads the server's answers by the board's rules. A snapshot that proves the file at the destination moves the tab there in one turn, one that proves it at the old path ends the follow there, and either way the text the tab holds unsaved is then written once, at that address, with the file time the tab held. Until then every classic write of the tab is held, and its save line says why. A session the life takes meanwhile takes the follow over, and the record's socket closes first.
//
// A first snapshot on the record's socket that holds no file proves nothing until the no-file bound has passed with no `removed`. At the old path, a `removed` within that bound, or a refused attach whose read of the old path answers 404, leaves the tab missing its file with its text kept and every automatic write held until the person's Save here; at the destination the same answers stop the board with the tab where it was, the refusal's read being of the destination and void once the record's attempt has passed.
//
// That hold lasts only while the tab is missing its file in the spell the record's mark was in, at the path it marked: another word that the file is gone while the tab stays missing it (a check whose read finds no file, a load that finds none) keeps the hold; once the tab has its file there again with no write or load (the person's Save here finding a file and asking, a check reading the file, a load keeping the tab's text over a file back there) or has followed a rename, writes go out as for any tab, and a later mark brings no hold back. The person's Save here under the hold is let through by a session still registered for the tab, and by a push of the board's left in doubt, which holds every other write again once the hold has ended, and which a session the tab takes after that finds in doubt for its first snapshot to answer.
//
// The record's socket waits under a bound until its snapshot or an answer that ends the attempt, and its read of a refusal under the attach bound, that read counting only for the load the tab held when it was asked. A session that hands its follow to the record lets its own socket go before the record dials the same id, and a move heard on a socket a release kept speaks for nothing once a session took the tab. Run as a peer window, on fake time.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import type { FileResponse } from "../api/types";
import { setSocketFactory, WS_RECONNECT_BACKOFF_MAX_MS } from "../api/transport";
import {
  bindFakeCanvas,
  boardTab,
  echoedSnapshot,
  SCENE_BUFFER,
  SCENE_MTIME,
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
  sceneSessionFor,
  SCENE_ATTACH_TIMEOUT_MS,
  SCENE_FALLBACK_SETTLE_MS,
  SCENE_FLUSH_TIMEOUT_MS,
  SCENE_SNAPSHOT_TIMEOUT_MS,
  type SceneSession,
} from "./sceneSync.svelte";
import {
  conflictDialog,
  forgetFileChecksForTests,
  isDocSavePaused,
  overwriteConflictedTab,
  rekeyTabsForRename,
  reloadTabFromDisk,
  renamesFollowed,
  saveMissingTabHere,
  saveTab,
  scheduleAutosave,
  scheduleMissingFileCheck,
  setTabContentByPerson,
  UNRESOLVED_LIVE_PUSH_REASON,
  type FileTab,
} from "./tabs.svelte";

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

  test("a live board whose save line says its file is moving, then a rename the page follows and the host's acquire at the new path: the save line no longer says the file is moving", async () => {
    const write = spyWrites();
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    greetedFollowDial(nextDial(), A, client);
    drawn(tab, canvas);
    await cmdS(tab);
    expect({ line: lineShows(tab), writes: write.mock.calls.length }, "fixture: the follow held the Cmd+S and its line says why").toEqual({ line: true, writes: 0 });
    rekeyTabsForRename(A, C);
    const session = acquireSceneSession(readTab(tab.id)!);

    expect({ taken: session !== null, dialed: dialOf(lastSceneSocket()).path, line: readTab(tab.id)?.saveError }).toEqual({ taken: true, dialed: C, line: null });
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

/// A Cmd+S of the tab as the layout holds it, waited on past a save's flush and its settle wait.
async function cmdS(tab: FileTab): Promise<void> {
  const saving = saveTab(readTab(tab.id)!);
  await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + SCENE_FALLBACK_SETTLE_MS + 1);
  await saving;
}

/// The file a read finds, for a path that is there.
const fileAt = (path: string): FileResponse => ({ path, content: TYPED, mtime: 1, mtime_ns: "1000000000" }) as FileResponse;

/// Every read of a file, answered 404 for each path in `gone` and with the file for any other; the paths read, in order.
function spyReads(gone: string[]): string[] {
  const read: string[] = [];
  vi.spyOn(api, "read").mockImplementation(async (path: string) => {
    read.push(path);
    if (gone.includes(path)) throw new ApiError(404, "not found");
    return fileAt(path);
  });
  vi.spyOn(api, "search").mockResolvedValue([]);
  return read;
}

/// What the person sees of the board's end: where the tab is, whether it is missing its file, its text, and its save line.
const endOf = (tab: FileTab) => ({
  path: readTab(tab.id)?.path,
  renames: renamesFollowed(tab.id),
  missing: readTab(tab.id)?.fileMissing != null,
  content: readTab(tab.id)?.content,
  unsaved: readTab(tab.id)?.unresolvedLiveSave === true,
  line: lineShows(tab),
});

/// Text typed in Source after a move on its way, and the record's lookup of the old path, checked and greeted.
function lookingUpFromSource(tab: FileTab) {
  const { sock, client } = liveBoard(tab);
  sock.frame(moved(A, B, client, intent(1), false));
  toSource(tab);
  typeInSource(tab);
  return { client, lookup: greetedFollowDial(nextDial(), A, client) };
}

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

describe("a board whose record finds its file gone from the old path", () => {
  test("a closing lookup cannot settle a held no-file snapshot at its deadline", async () => {
    const write = spyWrites();
    spyReads([]);
    const tab = installBoard();
    const { client, lookup } = lookingUpFromSource(tab);
    lookup.frame(echoedSnapshot(lookup, [], { mtime_ns: null }));
    lookup.readyState = WebSocket.CLOSING;
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 100);
    await cmdS(tab);
    expect(write).not.toHaveBeenCalled();
    expect(lookup.closedByClient).toBe(false);
    lookup.closeFromServer(1006);
    const retry = greetedFollowDial(nextDial(), A, client);
    retry.frame(echoedSnapshot(retry, []));
    await vi.advanceTimersByTimeAsync(1_000);
    expect(writesOf(write).map((w) => w.text)).toEqual([TYPED]);
  });

  test.each([
    ["a snapshot that holds no file, then removed within the bound", "removed"],
    ["a refused attach whose read of the old path answers 404", "refused"],
  ] as const)("the lookup meets %s: the tab is missing its file with the typed text kept, an autosave and a Cmd+S write nothing and say why, and nothing more is dialed", async (_case, how) => {
    const write = spyWrites();
    const read = spyReads([A]);
    const tab = installBoard();
    const { lookup } = lookingUpFromSource(tab);
    await oldPathGone(lookup, how);
    const reads = [...read];
    await autosave(tab);
    await cmdS(tab);
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);

    const { path, renames, missing, content, line } = endOf(tab);

    expect({ path, renames, missing, content, line, reads, writes: write.mock.calls.length, dialed: sceneSockets.length - dials, closed: lookup.closedByClient })
      .toEqual({ path: A, renames: 0, missing: true, content: TYPED, line: true, reads: how === "refused" ? [A] : [], writes: 0, dialed: 0, closed: true });
  });

  test("after a refused attach whose read of the old path answers 404, the person's Save here writes the typed text once at the old path, creating the file, while the autosave and the Cmd+S before it wrote nothing", async () => {
    const write = spyWrites();
    spyReads([A]);
    const tab = installBoard();
    const { lookup } = lookingUpFromSource(tab);
    await oldPathGone(lookup, "refused");
    await autosave(tab);
    await cmdS(tab);
    const held = write.mock.calls.length;
    await saveMissingTabHere(tab.id);
    await vi.advanceTimersByTimeAsync(0);

    expect({ held, writes: write.mock.calls.map((c) => ({ path: c[0], text: c[1], createOnly: c[c.length - 1] })), missing: readTab(tab.id)?.fileMissing != null })
      .toEqual({ held: 0, writes: [{ path: A, text: TYPED, createOnly: true }], missing: false });
  });

  test.each([
    ["a snapshot echoed at the old path with its file time", "file"],
    ["a snapshot that holds no file, with no removed within the bound", "tokenless"],
  ] as const)("text typed in Source after a move on its way, the newest socket answered by %s: the text is written once at the old path, and the tab is never missing its file (control)", async (_case, answer) => {
    const write = spyWrites();
    spyReads([]);
    const tab = installBoard();
    const session = acquireSceneSession(tab)!;
    bindFakeCanvas(session);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock, [sceneElement("there")]));
    sock.frame(moved(A, B, sock.query().get("client"), intent(1), false));
    toSource(tab);
    typeInSource(tab);
    await vi.advanceTimersByTimeAsync(1_000);
    const newest = lastSceneSocket();
    newest.open();
    newest.hello();
    newest.frame(echoedSnapshot(newest, [sceneElement("there")], answer === "file" ? {} : { mtime_ns: null }));
    await vi.advanceTimersByTimeAsync(SCENE_FLUSH_TIMEOUT_MS + 2_000);

    expect({ writes: writesOf(write).map((w) => ({ path: w.path, text: w.text })), missing: readTab(tab.id)?.fileMissing != null, path: readTab(tab.id)?.path })
      .toEqual({ writes: [{ path: A, text: TYPED }], missing: false, path: A });
  });

  test("a live board whose lookup is refused the attach: its session stops, the record reads the old path, and on a 404 there the tab is missing its file with the drawn text kept and written by no autosave or Cmd+S", async () => {
    const write = spyWrites();
    const read = spyReads([A]);
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    const lookup = greetedFollowDial(nextDial(), A, client);
    drawn(tab, canvas);
    await oldPathGone(lookup, "refused");
    const reads = [...read];
    await autosave(tab);
    await cmdS(tab);
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);

    expect({ reads, missing: readTab(tab.id)?.fileMissing != null, content: readTab(tab.id)?.content, writes: write.mock.calls.length, dialed: sceneSockets.length - dials })
      .toEqual({ reads: [A], missing: true, content: DRAWN, writes: 0, dialed: 0 });
  });
});

describe("a board whose record's probe finds no file at the destination", () => {
  test.each([
    ["a snapshot that holds no file, then removed within the bound", "removed"],
    ["a refused attach whose read of the destination answers 404", "refused"],
  ] as const)("the probe meets %s: the board stops with the tab at the old path, never missing its file, with no write, and the only path read is the destination", async (_case, how) => {
    const write = spyWrites();
    const read = spyReads([B]);
    const tab = installBoard();
    const { client, lookup } = lookingUpFromSource(tab);
    lookup.frame(moved(A, B, client, intent(1), true));
    const probe = greetedFollowDial(nextDial(), B, client);
    await oldPathGone(probe, how);
    await autosave(tab);
    await cmdS(tab);
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);

    expect({ ...endOf(tab), reads: read, writes: write.mock.calls.length, dialed: sceneSockets.length - dials })
      .toEqual({ path: A, renames: 0, missing: false, content: TYPED, unsaved: true, line: true, reads: how === "refused" ? [B] : [], writes: 0, dialed: 0 });
  });

  test("a refused probe whose read of the destination is still out when the board is back on the canvas: the session takes the follow and probes the destination, and the read's late 404 stops nothing and marks nothing", async () => {
    let answer: (gone: boolean) => void = () => {};
    vi.spyOn(api, "read").mockImplementation((path: string) => new Promise<FileResponse>((resolve, reject) => {
      answer = (gone) => (gone ? reject(new ApiError(404, "not found")) : resolve(fileAt(path)));
    }));
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    toSource(tab);
    const lookup = greetedFollowDial(nextDial(), A, client);
    lookup.frame(moved(A, B, client, intent(1), true));
    const probe = greetedFollowDial(nextDial(), B, client);
    probe.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
    probe.closeFromServer(1008);
    await vi.advanceTimersByTimeAsync(0);
    expect(vi.mocked(api.read).mock.calls.map((c) => c[0]), "fixture: the destination's read is out").toEqual([B]);
    backOnCanvas(tab);
    const taken = lastSceneSocket();
    answer(true);
    await vi.advanceTimersByTimeAsync(0);
    const open = sceneSockets.filter((s) => s.query().get("client") === client && !s.closedByClient && s.readyState !== 3);

    expect({ open: open.map(dialOf), takenIsOpen: open[0] === taken, missing: readTab(tab.id)?.fileMissing != null, line: lineShows(tab), path: readTab(tab.id)?.path })
      .toEqual({ open: [followDial(B, client)], takenIsOpen: true, missing: false, line: false, path: A });
  });
});

/// The save line of a write the record's absent file holds, as the person reads it.
const ABSENT_LINE = "this drawing's file is gone; Save here writes it again";

/// Whether the tab's save line says the absent file holds its writes.
const absentLineShows = (tab: FileTab) => readTab(tab.id)?.saveError === ABSENT_LINE;

/// Each write made: the path it went to, the text it carried and whether it creates only.
const createsOf = (write: ReturnType<typeof spyWrites>) => write.mock.calls.map((c) => ({ path: c[0], text: c[1], createOnly: c[c.length - 1] }));

/// A watcher's word about the tab's file at A, its check read once its wait has passed.
async function checkFile(tab: FileTab): Promise<void> {
  scheduleMissingFileCheck(tab.id, A);
  await vi.advanceTimersByTimeAsync(1_000);
}

/// Text typed in Source after a move on its way, the record's lookup refused the attach and its read of A answered 404: the tab is missing its file, and an autosave of it is held. `gone` holds A until a step takes it out.
async function absentFromSource(tab: FileTab, gone: string[]): Promise<void> {
  const { lookup } = lookingUpFromSource(tab);
  await oldPathGone(lookup, "refused");
  await autosave(tab);
  expect({ missing: readTab(tab.id)?.fileMissing != null, line: absentLineShows(tab), gone: gone.includes(A) }, "fixture: the tab is missing its file and its autosave is held").toEqual({ missing: true, line: true, gone: true });
}

describe("a board whose record found its file gone, once the tab has its file there again or has left the path", () => {
  afterEach(() => forgetFileChecksForTests());

  test.each([
    ["the person's Save here finds a file there and asks, and the person chooses Overwrite", "overwrite", A],
    ["a check of the file reads it there, then a Cmd+S", "check", A],
    ["a load keeps the tab's text over a file back there with other text, then a Cmd+S", "kept", A],
    ["a rename the page follows, then a Cmd+S", "rename", C],
  ] as const)("%s: the write goes out once with the typed text, and the save line no longer says the file is gone", async (_case, how, at) => {
    const write = spyWrites();
    const gone = [A];
    spyReads(gone);
    const tab = installBoard();
    await absentFromSource(tab, gone);
    const held = write.mock.calls.length;
    if (how === "overwrite") {
      gone.length = 0;
      await saveMissingTabHere(tab.id);
      await vi.advanceTimersByTimeAsync(0);
      expect({ asked: conflictDialog.open && conflictDialog.tabId === tab.id, writes: write.mock.calls.length }, "fixture: the Save here asks about the file it found").toEqual({ asked: true, writes: 0 });
      await overwriteConflictedTab();
      await vi.advanceTimersByTimeAsync(0);
    } else {
      if (how === "check") {
        gone.length = 0;
        await checkFile(tab);
      } else if (how === "kept") {
        vi.spyOn(api, "readStream").mockResolvedValue({ path: A, content: SCENE_BUFFER, mtime: 2, mtime_ns: "2000000000", writable: true } as Awaited<ReturnType<typeof api.readStream>>);
        await reloadTabFromDisk(tab.id);
      } else {
        rekeyTabsForRename(A, C);
      }
      await cmdS(tab);
    }

    expect({ held, writes: writesOf(write).map((w) => ({ path: w.path, text: w.text })), absentLine: absentLineShows(tab) })
      .toEqual({ held: 0, writes: [{ path: at, text: TYPED }], absentLine: false });
  });

  test("with the tab still missing its file: an autosave and a Cmd+S write nothing and say the file is gone, and the person's Save here writes the typed text once at the old path, creating the file (control)", async () => {
    const write = spyWrites();
    const gone = [A];
    spyReads(gone);
    const tab = installBoard();
    await absentFromSource(tab, gone);
    await cmdS(tab);
    const held = { writes: write.mock.calls.length, line: absentLineShows(tab) };
    await saveMissingTabHere(tab.id);
    await vi.advanceTimersByTimeAsync(0);

    expect({ held, writes: createsOf(write), missing: readTab(tab.id)?.fileMissing != null })
      .toEqual({ held: { writes: 0, line: true }, writes: [{ path: A, text: TYPED, createOnly: true }], missing: false });
  });

  test("a check reads the file there, and a later check finds it gone again: the tab is missing its file as any tab is, and neither an autosave nor a Cmd+S then says the drawing's file is gone", async () => {
    const write = spyWrites();
    const gone = [A];
    spyReads(gone);
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    toSource(tab);
    // Typed with no autosave armed, so no write is asked before the check.
    expect(setTabContentByPerson(readTab(tab.id)!, TYPED)).toBe("applied");
    const lookup = greetedFollowDial(nextDial(), A, client);
    await oldPathGone(lookup, "refused");
    const absent = { missing: readTab(tab.id)?.fileMissing != null, writes: write.mock.calls.length };
    gone.length = 0;
    await checkFile(tab);
    const back = { missing: readTab(tab.id)?.fileMissing != null, writes: write.mock.calls.length };
    gone.push(A);
    await checkFile(tab);
    const lines = [absentLineShows(tab)];
    const missing = readTab(tab.id)?.fileMissing != null;
    await autosave(tab);
    lines.push(absentLineShows(tab));
    const autosaved = writesOf(write).map((w) => ({ path: w.path, text: w.text }));
    await cmdS(tab);
    lines.push(absentLineShows(tab));

    expect({ absent, back, missing, lines, autosaved, writes: writesOf(write).map((w) => w.path) })
      .toEqual({ absent: { missing: true, writes: 0 }, back: { missing: false, writes: 0 }, missing: true, lines: [false, false, false], autosaved: [{ path: A, text: TYPED }], writes: [A, A] });
  });
});

describe("the person's Save here of a board whose record found its file gone", () => {
  test("its session, stopped when its lookup was refused, is still registered inside its release's linger: the Save here writes the drawn text once at the old path, creating the file", async () => {
    const write = spyWrites();
    spyReads([A]);
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    const lookup = greetedFollowDial(nextDial(), A, client);
    drawn(tab, canvas);
    await oldPathGone(lookup, "refused");
    // The host lets the session go as the tab turns missing, after its linger.
    releaseSceneSession(tab.id);
    expect({ missing: readTab(tab.id)?.fileMissing != null, registered: sceneSessionFor(tab.id) !== undefined }, "fixture: the tab is missing its file and its session is still registered").toEqual({ missing: true, registered: true });
    await saveMissingTabHere(tab.id);
    await vi.advanceTimersByTimeAsync(0);

    expect({ writes: createsOf(write), missing: readTab(tab.id)?.fileMissing != null }).toEqual({ writes: [{ path: A, text: DRAWN, createOnly: true }], missing: false });
  });

  /// A board at A with a push of its stroke on the wire when a move on its way is heard, which leaves that push in doubt; then the switch to Source, the typing there, and the record's lookup refused with a 404 read of A.
  async function absentWithPushInDoubt(tab: FileTab): Promise<void> {
    const { canvas, sock, client } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke", 2)];
    canvas.flushPendingLocal();
    expect(sock.frames("push").length, "fixture: a push of the board's is on the wire").toBe(1);
    sock.frame(moved(A, B, client, intent(1), false));
    expect(readTab(tab.id)?.unresolvedLivePush, "fixture: the push is in doubt").toBe(true);
    toSource(tab);
    typeInSource(tab);
    const lookup = greetedFollowDial(nextDial(), A, client);
    await oldPathGone(lookup, "refused");
    expect(readTab(tab.id)?.fileMissing != null, "fixture: the tab is missing its file").toBe(true);
  }

  test("a push of the board's left in doubt by a move on its way: the Save here writes the typed text once at the old path, creating the file, and the tab's saves are not paused", async () => {
    const write = spyWrites();
    spyReads([A]);
    const tab = installBoard();
    await absentWithPushInDoubt(tab);
    await saveMissingTabHere(tab.id);
    await vi.advanceTimersByTimeAsync(0);

    expect({ writes: createsOf(write), paused: isDocSavePaused(readTab(tab.id)!), missing: readTab(tab.id)?.fileMissing != null })
      .toEqual({ writes: [{ path: A, text: TYPED, createOnly: true }], paused: false, missing: false });
  });

  test("a push of the board's left in doubt, a Save here whose create fails, then a rename the page follows: the Cmd+S at the new path writes nothing, and the save line says the push is unconfirmed", async () => {
    const write = spyWrites();
    write.mockRejectedValueOnce(new ApiError(403, "forbidden"));
    spyReads([A]);
    const tab = installBoard();
    await absentWithPushInDoubt(tab);
    await saveMissingTabHere(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    const tried = createsOf(write);
    rekeyTabsForRename(A, C);
    await cmdS(tab);

    expect({ tried, writes: write.mock.calls.length, line: readTab(tab.id)?.saveError, paused: isDocSavePaused(readTab(tab.id)!) })
      .toEqual({ tried: [{ path: A, text: TYPED, createOnly: true }], writes: 1, line: UNRESOLVED_LIVE_PUSH_REASON, paused: true });
  });
});

/// Every read of a file held until `answer` is called for the last one: with a 404, or with the file.
function holdReads(): { answer(gone: boolean): void; paths(): string[] } {
  let answer: (gone: boolean) => void = () => {};
  const read = vi.spyOn(api, "read").mockImplementation((path: string) => new Promise<FileResponse>((resolve, reject) => {
    answer = (gone) => (gone ? reject(new ApiError(404, "not found")) : resolve(fileAt(path)));
  }));
  vi.spyOn(api, "search").mockResolvedValue([]);
  return { answer: (gone) => answer(gone), paths: () => read.mock.calls.map((c) => c[0]) };
}

describe("a board's record that waits on its socket or on its read", () => {
  test("a peer's pointer on the record's lookup after the hello, and no snapshot: once the snapshot's bound has passed, the record dials the old path again with the same id", () => {
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    toSource(tab);
    const lookup = greetedFollowDial(nextDial(), A, client);
    lookup.frame({ type: "cursor", id: 7, w: "w-peer", x: 1, y: 2 });
    vi.advanceTimersByTime(SCENE_SNAPSHOT_TIMEOUT_MS);
    const again = nextDial();

    expect({ closed: lookup.closedByClient, dial: dialOf(again) }).toEqual({ closed: true, dial: followDial(A, client) });
  });

  test("a refused attach whose read of the old path never answers: once the attach bound has passed, the record dials the old path again, and the read's late 404 then marks nothing", async () => {
    const reads = holdReads();
    const tab = installBoard();
    const { client, lookup } = lookingUpFromSource(tab);
    const token = readTab(tab.id)!.savedMtimeNs;
    expect(token, "fixture: the tab names the file's time").not.toBeNull();
    lookup.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
    lookup.closeFromServer(1008);
    await vi.advanceTimersByTimeAsync(0);
    expect(reads.paths(), "fixture: the read of the old path is out").toEqual([A]);
    vi.advanceTimersByTime(SCENE_ATTACH_TIMEOUT_MS);
    const again = nextDial();
    reads.answer(true);
    await vi.advanceTimersByTimeAsync(0);

    expect({ dial: dialOf(again), open: !again.closedByClient, missing: readTab(tab.id)?.fileMissing != null, token: readTab(tab.id)?.savedMtimeNs })
      .toEqual({ dial: followDial(A, client), open: true, missing: false, token });
  });

  test("a refused attach whose read of the old path is still out when a Reload installs the file's text: the read's late 404 leaves the tab with its file and the file time the Reload gave it", async () => {
    const reads = holdReads();
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    toSource(tab);
    const lookup = greetedFollowDial(nextDial(), A, client);
    lookup.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
    lookup.closeFromServer(1008);
    await vi.advanceTimersByTimeAsync(0);
    expect(reads.paths(), "fixture: the read of the old path is out").toEqual([A]);
    vi.spyOn(api, "readStream").mockResolvedValue({ path: A, content: SCENE_BUFFER, mtime: 3, mtime_ns: "3000000000", writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    await reloadTabFromDisk(tab.id);
    expect(readTab(tab.id)?.savedMtimeNs, "fixture: the Reload installed the file").toBe("3000000000");
    reads.answer(true);
    await vi.advanceTimersByTimeAsync(0);

    expect({ missing: readTab(tab.id)?.fileMissing != null, token: readTab(tab.id)?.savedMtimeNs, path: readTab(tab.id)?.path })
      .toEqual({ missing: false, token: "3000000000", path: A });
  });

  /// A Reload of the tab whose read is held until `install` lets it answer with the file's text and the time 3000000000; `done` is the Reload's end.
  async function heldReload(tab: FileTab): Promise<{ install(): void; done: Promise<unknown> }> {
    let answer: () => void = () => {};
    vi.spyOn(api, "readStream").mockImplementation(() => new Promise((resolve) => {
      answer = () => resolve({ path: A, content: SCENE_BUFFER, mtime: 3, mtime_ns: "3000000000", writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    }));
    const done = reloadTabFromDisk(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    expect(readTab(tab.id)?.loading, "fixture: the Reload reads").toBe(true);
    return { install: () => answer(), done };
  }

  /// Move time on until a socket is dialed after the ones there are now, or the backoff's cap has passed twice with none: each dial made, at most one.
  function dialedNext(): ReturnType<typeof dialOf>[] {
    const dials = sceneSockets.length;
    for (let waited = 0; sceneSockets.length === dials && waited < WS_RECONNECT_BACKOFF_MAX_MS * 2; waited += 50) vi.advanceTimersByTime(50);
    return sceneSockets.slice(dials).map(dialOf);
  }

  /// What the person sees of the tab once the refusal's read answered: whether it is missing its file, its file time, whether it reads unsaved and whether its save line says something.
  const afterRead = (tab: FileTab) => ({
    missing: readTab(tab.id)?.fileMissing != null,
    token: readTab(tab.id)?.savedMtimeNs,
    unsaved: readTab(tab.id)?.unresolvedLiveSave === true,
    line: lineShows(tab),
  });

  test.each([
    ["of the old path", "lookup"],
    ["of the destination its lookup named, as a probe", "probe"],
  ] as const)("a Reload begun before a refused attach %s, whose read is still out when the Reload installs the file's text: the read's 404 leaves the tab with its file and the Reload's file time, stops nothing, and the same phase is dialed again with the board's id", async (_case, phase) => {
    const reads = holdReads();
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    toSource(tab);
    let refused = greetedFollowDial(nextDial(), A, client);
    if (phase === "probe") {
      refused.frame(moved(A, B, client, intent(1), true));
      refused = greetedFollowDial(nextDial(), B, client);
    }
    const reload = await heldReload(tab);
    refused.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
    refused.closeFromServer(1008);
    await vi.advanceTimersByTimeAsync(0);
    expect(reads.paths(), "fixture: the refusal's read is out").toEqual([phase === "probe" ? B : A]);
    reload.install();
    await reload.done;
    expect(readTab(tab.id)?.savedMtimeNs, "fixture: the Reload installed the file").toBe("3000000000");
    reads.answer(true);
    await vi.advanceTimersByTimeAsync(0);
    const seen = afterRead(tab);

    expect({ seen, dialed: dialedNext(), path: readTab(tab.id)?.path })
      .toEqual({ seen: { missing: false, token: "3000000000", unsaved: false, line: false }, dialed: [followDial(phase === "probe" ? B : A, client)], path: A });
  });

  test("a refused attach whose read of the old path answers 404 while a Reload begun after the refusal still reads: the tab is not missing its file and keeps its file time (control)", async () => {
    const reads = holdReads();
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    toSource(tab);
    const lookup = greetedFollowDial(nextDial(), A, client);
    const token = readTab(tab.id)!.savedMtimeNs;
    expect(token, "fixture: the tab names the file's time").not.toBeNull();
    lookup.frame({ type: "error", reason: "attach-failed", message: "attach-failed" });
    lookup.closeFromServer(1008);
    await vi.advanceTimersByTimeAsync(0);
    expect(reads.paths(), "fixture: the read of the old path is out").toEqual([A]);
    const reload = await heldReload(tab);
    reads.answer(true);
    await vi.advanceTimersByTimeAsync(0);
    const seen = afterRead(tab);
    reload.install();
    await reload.done;

    expect({ seen, dialed: dialedNext() }).toEqual({ seen: { missing: false, token, unsaved: false, line: false }, dialed: [followDial(A, client)] });
  });
});

describe("a board stopped while a watcher's reload of its file reads", () => {
  /// A live board, background red picked on it where `picked`, left for Source after a move on its way; the watcher says its file was removed and its reload of the clean tab reads, held; then the record's lookup is refused as unable to verify the board: the stop's save line, the tab's file time then, and the reload's answer with the file's text and the time 3000000000.
  async function stoppedWhileReloading(tab: FileTab, picked: boolean): Promise<{ line: string | null | undefined; token: string | null | undefined; answer(): void }> {
    const { canvas, sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    if (picked) {
      canvas.pendingAppState = { viewBackgroundColor: "#ff0000" };
      canvas.flushPendingLocal();
    }
    toSource(tab);
    const lookup = greetedFollowDial(nextDial(), A, client);
    let answer: (() => void) | null = null;
    vi.spyOn(api, "readStream").mockImplementation(() => new Promise((resolve) => {
      answer = () => resolve({ path: A, content: SCENE_BUFFER, mtime: 3, mtime_ns: "3000000000", writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    }));
    scheduleMissingFileCheck(tab.id, A);
    for (let waited = 0; answer === null && waited < 10_000; waited += 50) await vi.advanceTimersByTimeAsync(50);
    expect(answer, "fixture: the watcher's reload reads").not.toBeNull();
    lookup.frame({ type: "error", reason: "move-unverified", message: "move-unverified" });
    const line = readTab(tab.id)?.saveError;
    expect({ line: line != null, unsaved: readTab(tab.id)?.unresolvedLiveSave }, "fixture: the board stopped").toEqual({ line: true, unsaved: true });
    return { line, token: readTab(tab.id)?.savedMtimeNs, answer: () => answer!() };
  }

  test("a clean board: the reload's answer installs nothing, the tab keeps its file time, the stop's line and its unsaved mark, and back on the canvas nothing is dialed", async () => {
    const tab = installBoard();
    const { line, token, answer } = await stoppedWhileReloading(tab, false);
    answer();
    await vi.advanceTimersByTimeAsync(0);
    const dials = sceneSockets.length;
    backOnCanvas(tab);
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);

    expect({ token: readTab(tab.id)?.savedMtimeNs, line: readTab(tab.id)?.saveError, unsaved: readTab(tab.id)?.unresolvedLiveSave, dialed: sceneSockets.length - dials })
      .toEqual({ token, line, unsaved: true, dialed: 0 });
  });

  test("a board with a background picked: the reload's answer installs nothing, and the session the board takes back on the canvas still claims the pick and dials nothing", async () => {
    const tab = installBoard();
    const { line, answer } = await stoppedWhileReloading(tab, true);
    answer();
    await vi.advanceTimersByTimeAsync(0);
    const dials = sceneSockets.length;
    const session = backOnCanvas(tab);
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);

    expect({ claim: session?.closeReading().appStateClaim, line: readTab(tab.id)?.saveError, unsaved: readTab(tab.id)?.unresolvedLiveSave, dialed: sceneSockets.length - dials })
      .toEqual({ claim: true, line, unsaved: true, dialed: 0 });
  });
});

describe("a live board's session that hands its follow to the record", () => {
  test.each([
    ["a refused attach, whose read of the old path finds the file", { type: "error", reason: "attach-failed", message: "attach-failed" }],
    ["a refusal for good", { type: "error", reason: "doc-too-large", message: "doc-too-large" }],
  ] as const)("its lookup meets %s: when the record dials the board's id, the session's socket is already closed by the page", async (_case, frame) => {
    spyReads([]);
    const tab = installBoard();
    const { sock, client } = liveBoard(tab);
    sock.frame(moved(A, B, client, intent(1), false));
    const lookup = greetedFollowDial(nextDial(), A, client);
    // At each dial, how many sockets that carry the board's id are still open.
    const openWithId: number[] = [];
    setSocketFactory((url) => {
      openWithId.push(sceneSockets.filter((s) => s.query().get("client") === client && !s.closedByClient && s.readyState !== 3).length);
      return new FakeSceneSocket(url) as unknown as WebSocket;
    });
    lookup.frame(frame);
    await vi.advanceTimersByTimeAsync(0);
    const own = nextDial();

    expect({ openAtDial: openWithId[openWithId.length - 1], sessionClosed: lookup.closedByClient, dial: dialOf(own) })
      .toEqual({ openAtDial: 0, sessionClosed: true, dial: followDial(A, client) });
  });
});

describe("a move heard on a socket a release kept, once a session took the tab back", () => {
  /// A board at A with a push of its stroke on the wire, left for Source with no typing, its socket kept for the push's answer; then back on the canvas, where a session takes the tab and its socket's echoed snapshot attaches it.
  function takenBackWhileWaiting(tab: FileTab): { kept: FakeSceneSocket; taken: FakeSceneSocket; client: string | null } {
    const { canvas, sock, client } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke", 2)];
    canvas.flushPendingLocal();
    expect(sock.frames("push").length, "fixture: a push of the board's is on the wire").toBe(1);
    toSource(tab);
    expect(sock.closedByClient, "fixture: the socket stays for the push's answer").toBe(false);
    expect(backOnCanvas(tab), "fixture: the board takes a session").not.toBeNull();
    const taken = lastSceneSocket();
    taken.open();
    taken.hello();
    taken.frame(echoedSnapshot(taken, [sceneElement("there")]));
    expect(readTab(tab.id)?.doc?.state, "fixture: the session holds the tab").toBe("attached");
    return { kept: sock, taken, client };
  }

  test.each([
    ["a move on its way", "valid"],
    ["a move that names another board", "invalid"],
  ] as const)("%s on the kept socket: the session keeps its socket, nothing more is dialed, and a Cmd+S is neither held nor stopped", async (_case, word) => {
    spyWrites();
    const tab = installBoard();
    const { kept, taken, client } = takenBackWhileWaiting(tab);
    kept.frame(moved(A, B, word === "valid" ? client : "another-board", intent(1), false));
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);
    await cmdS(tab);

    expect({ keptClosed: kept.closedByClient, takenOpen: !taken.closedByClient, dialed: sceneSockets.length - dials, line: readTab(tab.id)?.saveError ?? null, state: readTab(tab.id)?.doc?.state })
      .toEqual({ keptClosed: true, takenOpen: true, dialed: 0, line: null, state: "attached" });
  });
});

describe("a board whose record found its file gone, told again that its file is gone while the tab stays missing it", () => {
  afterEach(() => forgetFileChecksForTests());

  test.each([
    ["a check of the file whose read finds no file there", "check"],
    ["a load that finds no file there", "load"],
  ] as const)("%s, then a Cmd+S: nothing is written, the tab is still missing its file, and the save line says the drawing's file is gone", async (_case, how) => {
    const write = spyWrites();
    const gone = [A];
    const read = spyReads(gone);
    const tab = installBoard();
    await absentFromSource(tab, gone);
    const loads = vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(404, "not found"));
    if (how === "check") await checkFile(tab);
    else await reloadTabFromDisk(tab.id);
    expect({ reads: read.length, loads: loads.mock.calls.length }, "fixture: the word read the old path and found no file").toEqual(how === "check" ? { reads: 2, loads: 0 } : { reads: 1, loads: 1 });
    await cmdS(tab);

    expect({ writes: write.mock.calls.length, missing: readTab(tab.id)?.fileMissing != null, line: absentLineShows(tab) })
      .toEqual({ writes: 0, missing: true, line: true });
  });
});

describe("a board whose record found its file gone, back with its file when a session takes it", () => {
  test("a push of the board's left in doubt, the person's Save here whose create meets a file there, then a session taken at once whose first snapshot answers the push: a Cmd+S whose flush the server does not answer within its bound writes the drawn text once at the old path, naming the file time the snapshot gave, and says nothing of an unconfirmed push", async () => {
    const write = spyWrites();
    spyReads([A]);
    const tab = installBoard();
    const { canvas, sock, client } = liveBoard(tab);
    canvas.pending = [sceneElement("stroke", 2)];
    canvas.flushPendingLocal();
    readTab(tab.id)!.content = DRAWN;
    expect(sock.frames("push").length, "fixture: a push of the board's is on the wire").toBe(1);
    sock.frame(moved(A, B, client, intent(1), false));
    const lookup = greetedFollowDial(nextDial(), A, client);
    await oldPathGone(lookup, "refused");
    // The host lets the session go as the tab turns missing.
    releaseSceneSession(tab.id, { immediate: true });
    expect({ missing: readTab(tab.id)?.fileMissing != null, pushInDoubt: readTab(tab.id)?.unresolvedLivePush }, "fixture: the tab is missing its file with the push in doubt").toEqual({ missing: true, pushInDoubt: true });
    write.mockRejectedValueOnce(new ApiError(409, "write conflict", { code: "write_conflict", current_mtime: 3, current_mtime_ns: "3000000000" }));
    await saveMissingTabHere(tab.id);
    await vi.advanceTimersByTimeAsync(0);
    expect({ tried: createsOf(write), missing: readTab(tab.id)?.fileMissing != null, asked: conflictDialog.open && conflictDialog.tabId === tab.id }, "fixture: the create met a file there").toEqual({ tried: [{ path: A, text: DRAWN, createOnly: true }], missing: false, asked: true });
    const session = acquireSceneSession(readTab(tab.id)!);
    expect(session, "fixture: the board takes a session").not.toBeNull();
    bindFakeCanvas(session!);
    const taken = lastSceneSocket();
    taken.open();
    taken.hello();
    // The authority holds the pushed stroke and has not written it.
    taken.frame(echoedSnapshot(taken, [sceneElement("there"), sceneElement("stroke", 2)], { dirty: true }));
    await cmdS(tab);

    expect({ writes: writesOf(write).slice(1), line: readTab(tab.id)?.saveError ?? null, pushInDoubt: readTab(tab.id)?.unresolvedLivePush === true })
      .toEqual({ writes: [{ path: A, text: DRAWN, token: SCENE_MTIME }], line: null, pushInDoubt: false });
  });
});

describe("a board's record that hears a move on its way on its lookup", () => {
  test("a move on its way heard while the record's echoed first snapshot with no file time waits: the record dials the old path again with the same id and resume=1, the board is not stopped, and once that dial's snapshot proves the file there the text typed in Source is written once there", async () => {
    const write = spyWrites();
    spyReads([]);
    const tab = installBoard();
    const { client, lookup } = lookingUpFromSource(tab);
    lookup.frame(echoedSnapshot(lookup, [sceneElement("there")], { mtime_ns: null }));
    lookup.frame(moved(A, B, client, intent(1), false));
    const dials = sceneSockets.length;
    for (let waited = 0; sceneSockets.length === dials && waited < 30_000; waited += 50) vi.advanceTimersByTime(50);
    const redials = sceneSockets.slice(dials).map(dialOf);
    const atRedial = { closed: lookup.closedByClient, sent: lookup.sent.length, unsaved: readTab(tab.id)?.unresolvedLiveSave === true };
    const redial = sceneSockets.length > dials ? lastSceneSocket() : null;
    if (redial !== null) {
      redial.open();
      redial.hello();
      redial.frame(echoedSnapshot(redial, [sceneElement("there")]));
    }
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ redials, atRedial, path: readTab(tab.id)?.path, writes: writesOf(write).map((w) => ({ path: w.path, text: w.text })) }).toEqual({
      redials: [followDial(A, client)],
      atRedial: { closed: true, sent: 0, unsaved: false },
      path: A,
      writes: [{ path: A, text: TYPED }],
    });
  });

  test("a move on its way heard on the record's lookup after the hello and before any snapshot stops the board (control)", async () => {
    const write = spyWrites();
    spyReads([]);
    const tab = installBoard();
    const { client, lookup } = lookingUpFromSource(tab);
    lookup.frame(moved(A, B, client, intent(1), false));
    const dials = sceneSockets.length;
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MAX_MS * 2);
    await autosave(tab);

    expect({ dialed: sceneSockets.length - dials, closed: lookup.closedByClient, unsaved: readTab(tab.id)?.unresolvedLiveSave === true, line: lineShows(tab), writes: write.mock.calls.length })
      .toEqual({ dialed: 0, closed: true, unsaved: true, line: true, writes: 0 });
  });
});
