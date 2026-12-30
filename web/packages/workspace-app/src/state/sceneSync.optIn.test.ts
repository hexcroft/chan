// @vitest-environment jsdom
//
// A board's opt-in to move frames: every dial of a tab's life asks for them with the life's client id, resuming it once a server echoed it or the board holds work; the first snapshot on each such socket must echo that id and name the dialed path before the board takes it or sends anything; an older server's snapshot, which echoes nothing, makes a fresh life that holds no work a legacy board for good, and stops one that holds work; and a server that cannot bind the id stops the board for its life, its claim kept, until the person reopens or reloads the tab. On fake time.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { api, sessionWindowId } from "../api/client";
import { WS_RECONNECT_BACKOFF_MIN_MS } from "../api/transport";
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
import { acquireSceneSession, releaseSceneSession, resetSceneSyncForTests, type SceneSession } from "./sceneSync.svelte";
import { closeTab, reloadTabFromDisk, reopenClosedTab, type FileTab } from "./tabs.svelte";

const PANE = "pane-board-opt-in";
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

/// Board tabs at `paths` in the layout, as the layout holds them.
function installBoards(...paths: string[]): FileTab[] {
  const tabs = paths.map((path) => boardTab({ path }));
  resetLayout(tabs, { id: PANE });
  return tabs.map((t) => readTab(t.id)!);
}

/// A session for `tab` with a board bound, its socket open and greeted, no snapshot yet.
function greeted(tab: FileTab): { session: SceneSession; canvas: FakeCanvas; sock: FakeSceneSocket } {
  const session = acquireSceneSession(tab)!;
  const canvas = bindFakeCanvas(session);
  const sock = lastSceneSocket();
  sock.open();
  sock.hello();
  return { session, canvas, sock };
}

/// The same, attached at a first snapshot that echoes the socket's id.
function admitted(tab: FileTab): { session: SceneSession; canvas: FakeCanvas; sock: FakeSceneSocket } {
  const at = greeted(tab);
  at.sock.frame(echoedSnapshot(at.sock));
  return at;
}

/// Move time on until a socket is dialed after the ones there are now, and hand it back.
function nextDial(): FakeSceneSocket {
  const dials = sceneSockets.length;
  for (let waited = 0; sceneSockets.length === dials && waited < 30_000; waited += 50) vi.advanceTimersByTime(50);
  expect(sceneSockets.length).toBe(dials + 1);
  return lastSceneSocket();
}

/// The dials made at `path`, in order.
const dialsAt = (path: string) => sceneSockets.filter((s) => s.query().get("path") === path);

/// What a dial asked for of the opt-in.
const optIn = (sock: FakeSceneSocket) => ({ move: sock.query().get("move"), client: sock.query().get("client"), resume: sock.query().get("resume") });

/// What a person reads of the tab's save: whether it reads unsaved and whether a line says why.
const saveLine = (tab: FileTab) => ({ unsaved: readTab(tab.id)?.unresolvedLiveSave === true, line: readTab(tab.id)?.saveError != null });

describe("a board's dial", () => {
  test("a board's first dial opts in to move frames with a client id of its own and asks to resume nothing", () => {
    const [a, b] = installBoards("boards/a.excalidraw", "boards/b.excalidraw");
    acquireSceneSession(a!);
    acquireSceneSession(b!);
    const [first, other] = [dialsAt("boards/a.excalidraw")[0]!, dialsAt("boards/b.excalidraw")[0]!];
    const client = first.query().get("client");

    const asked = (key: string) => first.query().get(key);

    expect({
      query: { path: asked("path"), w: asked("w"), replace_retry: asked("replace_retry"), move: asked("move"), resume: asked("resume") },
      minted: typeof client === "string" && client.length > 0,
      ownId: client !== other.query().get("client"),
    }).toEqual({
      query: { path: "boards/a.excalidraw", w: sessionWindowId(), replace_retry: "1", move: "1", resume: null },
      minted: true,
      ownId: true,
    });
  });

  test("a board dials again with the same id and resume=1 once a server echoed it, and once it holds a claim before any echo, while one that holds nothing and heard no echo dials with an id of its own", () => {
    const [echoed, claimed, empty] = installBoards("boards/echoed.excalidraw", "boards/claimed.excalidraw", "boards/empty.excalidraw");
    admitted(echoed!).sock.closeFromServer(1006);
    const holding = greeted(claimed!);
    holding.canvas.pendingAppState = MINE;
    holding.canvas.flushPendingLocal();
    holding.sock.closeFromServer(1006);
    greeted(empty!).sock.closeFromServer(1006);
    vi.advanceTimersByTime(WS_RECONNECT_BACKOFF_MIN_MS);
    const dials = (path: string) => dialsAt(path).map(optIn);
    const [e, c, n] = [dials("boards/echoed.excalidraw"), dials("boards/claimed.excalidraw"), dials("boards/empty.excalidraw")];

    expect({
      echoed: { count: e.length, same: e[1]?.client === e[0]?.client, resume: e.map((d) => d.resume) },
      claimed: { count: c.length, same: c[1]?.client === c[0]?.client, resume: c.map((d) => d.resume) },
      empty: { count: n.length, fresh: n[1]?.client !== n[0]?.client && n[1]?.client != null, resume: n.map((d) => d.resume) },
    }).toEqual({
      echoed: { count: 2, same: true, resume: [null, "1"] },
      claimed: { count: 2, same: true, resume: [null, "1"] },
      empty: { count: 2, fresh: true, resume: [null, null] },
    });
  });

  test("every dial of a board's life carries one id, a new session's of the life included", () => {
    const [tab] = installBoards("boards/life.excalidraw");
    const { session: first, sock } = admitted(tab!);
    sock.closeFromServer(1006);
    const back = nextDial();
    back.open();
    back.hello();
    back.frame(echoedSnapshot(back));
    // The board leaves for Source and comes back: a new session of the life.
    releaseSceneSession(tab!.id, { immediate: true, untilAnswered: true });
    vi.advanceTimersByTime(5_000);
    const next = acquireSceneSession(tab!)!;
    const dials = dialsAt("boards/life.excalidraw").map(optIn);

    expect({ newSession: next !== first, ids: new Set(dials.map((d) => d.client)).size, moves: dials.map((d) => d.move), resume: dials.map((d) => d.resume) })
      .toEqual({ newSession: true, ids: 1, moves: ["1", "1", "1"], resume: [null, "1", "1"] });
  });
});

describe("a board's first snapshot on a socket that opted in", () => {
  /// A board whose canvas holds a stroke of its own and has moved its pointer, at a first snapshot `answer` builds from the socket.
  function answeredWith(answer: (sock: FakeSceneSocket) => Record<string, unknown>) {
    const [tab] = installBoards("boards/b.excalidraw");
    const { session, canvas, sock } = greeted(tab!);
    canvas.pending = [sceneElement("stroke", 2)];
    session.sendCursor(3, 4);
    const before = { version: tab!.authorityVersion ?? null, mtimeNs: tab!.savedMtimeNs ?? null };
    sock.frame(answer(sock));
    vi.advanceTimersByTime(60_000);
    return {
      handed: canvas.snapshots.length,
      sent: sock.sent,
      dials: sceneSockets.length,
      tokens: { version: tab!.authorityVersion ?? null, mtimeNs: tab!.savedMtimeNs ?? null },
      before,
      reaches: session.reachesAuthority(),
      ...saveLine(tab!),
    };
  }

  test("one that echoes another client id stops the board: nothing of it is taken or sent, nothing is dialed again, and the tab reads unsaved with its line", () => {
    const read = answeredWith((sock) => sceneSnapshot([sceneElement("theirs")], { client: "another-board", path: sock.query().get("path")! }));

    expect(read).toEqual({ handed: 0, sent: [], dials: 1, tokens: read.before, before: read.before, reaches: false, unsaved: true, line: true });
  });

  test("one that echoes the id but names another path stops the board the same way", () => {
    const read = answeredWith((sock) => echoedSnapshot(sock, [sceneElement("theirs")], { path: "boards/elsewhere.excalidraw" }));

    expect(read).toEqual({ handed: 0, sent: [], dials: 1, tokens: read.before, before: read.before, reaches: false, unsaved: true, line: true });
  });

  test("one that echoes nothing and names another path, at a work-free first open, stops the board: nothing of it is taken or sent, nothing is dialed again, and the tab reads unsaved with its line", () => {
    const [tab] = installBoards("boards/b.excalidraw");
    const { session, canvas, sock } = greeted(tab!);
    const before = { version: tab!.authorityVersion ?? null, mtimeNs: tab!.savedMtimeNs ?? null };
    sock.frame(sceneSnapshot([sceneElement("theirs")], { path: "boards/other.excalidraw" }));
    vi.advanceTimersByTime(60_000);

    expect({ handed: canvas.snapshots.length, sent: sock.sent, dials: sceneSockets.length, tokens: { version: tab!.authorityVersion ?? null, mtimeNs: tab!.savedMtimeNs ?? null },
      reaches: session.reachesAuthority(), ...saveLine(tab!) })
      .toEqual({ handed: 0, sent: [], dials: 1, tokens: before, reaches: false, unsaved: true, line: true });
  });

  test("one that echoes nothing, on a socket of a life a server already admitted, stops the board the same way", () => {
    const [tab] = installBoards("boards/b.excalidraw");
    const { session, canvas, sock } = admitted(tab!);
    sock.closeFromServer(1006);
    const back = nextDial();
    back.open();
    back.hello();
    const before = { version: tab!.authorityVersion ?? null, mtimeNs: tab!.savedMtimeNs ?? null };
    canvas.pending = [sceneElement("stroke", 2)];
    back.frame(sceneSnapshot([sceneElement("theirs")], { version: 7, mtime_ns: "7000000000" }));
    vi.advanceTimersByTime(60_000);

    expect({ handed: canvas.snapshots.length, sent: back.sent, dials: sceneSockets.length, tokens: { version: tab!.authorityVersion ?? null, mtimeNs: tab!.savedMtimeNs ?? null },
      reaches: session.reachesAuthority(), ...saveLine(tab!) })
      .toEqual({ handed: 1, sent: [], dials: 2, tokens: before, reaches: false, unsaved: true, line: true });
  });

  /// A drawing's text that is not the saved text: one stroke the file does not hold.
  const EDITED = JSON.stringify({ type: "excalidraw", version: 2, source: "test", elements: [sceneElement("edited", 2)], appState: {}, files: {} });

  test.each([
    ["an appState key picked", SCENE_BUFFER, true, true],
    ["text that differs from its saved text", EDITED, false, false],
  ] as const)("one that echoes nothing, at a first open of a board that holds work (%s), stops the board: nothing of it is taken or sent, nothing is dialed again, the work is kept, and the tab reads unsaved with its line", (_work, content, pick, claim) => {
    const made = boardTab({ path: "boards/b.excalidraw", content });
    resetLayout([made], { id: PANE });
    const tab = readTab(made.id)!;
    const { session, canvas, sock } = greeted(tab);
    if (pick) {
      canvas.pendingAppState = MINE;
      canvas.flushPendingLocal();
    }
    sock.frame(sceneSnapshot([sceneElement("theirs")], { version: 7, mtime_ns: "7000000000" }));
    vi.advanceTimersByTime(60_000);

    expect({ handed: canvas.snapshots.length, sent: sock.sent, dials: sceneSockets.length, reaches: session.reachesAuthority(),
      kept: { claim: session.closeReading().appStateClaim, content: readTab(tab.id)?.content }, ...saveLine(tab) })
      .toEqual({ handed: 0, sent: [], dials: 1, reaches: false, kept: { claim, content }, unsaved: true, line: true });
  });

  test("a first open that echoes nothing runs as a legacy board, and every later dial of its life opts in to nothing, a claim held or not", () => {
    const [tab] = installBoards("boards/b.excalidraw");
    const { canvas, sock } = greeted(tab!);
    const firstDial = optIn(sock);
    sock.frame(sceneSnapshot([sceneElement("theirs")]));
    const taken = { handed: canvas.snapshots.length, state: tab!.doc?.state };
    sock.closeFromServer(1006);
    canvas.pendingAppState = MINE;
    canvas.flushPendingLocal();
    const back = nextDial();
    back.open();
    back.hello();
    back.frame(sceneSnapshot([sceneElement("theirs")]));
    const retaken = { handed: canvas.snapshots.length, pushed: back.frames("push").length };
    releaseSceneSession(tab!.id, { immediate: true });
    acquireSceneSession(tab!);
    const later = sceneSockets.slice(1).map(optIn);

    expect({ firstDial: { move: firstDial.move, minted: firstDial.client !== null, resume: firstDial.resume }, taken, retaken, later }).toEqual({
      firstDial: { move: "1", minted: true, resume: null },
      taken: { handed: 1, state: "attached" },
      retaken: { handed: 2, pushed: 1 },
      later: [{ move: null, client: null, resume: null }, { move: null, client: null, resume: null }],
    });
  });

  test("nothing goes out on the socket before that snapshot echoes the id, no pointer, push or answer to a challenge, and all of it goes once it has", () => {
    const [tab] = installBoards("boards/b.excalidraw");
    const { session, canvas, sock } = greeted(tab!);
    canvas.pending = [sceneElement("stroke", 2)];
    canvas.pendingAppState = MINE;
    canvas.flushPendingLocal();
    session.sendCursor(5, 6);
    vi.advanceTimersByTime(200);
    sock.frame({ type: "retry-push", replace: "1" });
    const before = [...sock.sent];
    sock.frame(echoedSnapshot(sock));
    session.sendCursor(7, 8);
    vi.advanceTimersByTime(200);

    expect({ before, after: sock.frames().map((f) => f.type) }).toEqual({ before: [], after: ["push", "cursor"] });
  });
});

describe("a board the server cannot bind", () => {
  /// An admitted board with an appState key picked, its push carrying it on the wire, and the server's refusal of the id by `reason` closing the socket.
  function refused(tab: FileTab, reason: string) {
    const { session, canvas, sock } = admitted(tab);
    canvas.pendingAppState = MINE;
    canvas.flushPendingLocal();
    const stopped = sock.query().get("client");
    sock.frame({ type: "error", reason, message: reason });
    sock.closeFromServer(1008);
    vi.advanceTimersByTime(60_000);
    return { session, stopped, pushed: sock.frames("push").length };
  }

  test("a refusal that it cannot verify the board stops it for its tab's life: no redial, its claim kept for a session the life takes later, which dials nothing, the tab unsaved with its line, and a reopen dials with an id of its own and edits live", async () => {
    const [tab] = installBoards("boards/b.excalidraw");
    const { session, stopped, pushed } = refused(tab!, "move-unverified");
    const atStop = { dials: sceneSockets.length, claim: session.closeReading().appStateClaim, ...saveLine(tab!) };
    releaseSceneSession(tab!.id, { immediate: true });
    const again = acquireSceneSession(tab!)!;
    vi.advanceTimersByTime(60_000);
    const reacquired = { dials: sceneSockets.length, claim: again.closeReading().appStateClaim, ...saveLine(tab!) };
    await closeTab(PANE, tab!.id, { force: true });
    reopenClosedTab();
    const reopened = readTab(tab!.id)!;
    const { canvas, sock } = greeted(reopened);
    sock.frame(echoedSnapshot(sock));
    canvas.pending = [sceneElement("after", 3)];
    canvas.flushPendingLocal();

    expect({ pushed, atStop, reacquired, reopen: { fresh: sock.query().get("client") !== stopped, resume: sock.query().get("resume"), state: reopened.doc?.state, pushed: sock.frames("push").length } })
      .toEqual({
        pushed: 1,
        atStop: { dials: 1, claim: true, unsaved: true, line: true },
        reacquired: { dials: 1, claim: true, unsaved: true, line: true },
        reopen: { fresh: true, resume: null, state: "attached", pushed: 1 },
      });
  });

  test("a refusal of the board's id as in use stops it the same way, and a Reload the person chooses has the life dial again with an id of its own", async () => {
    const [tab] = installBoards("boards/b.excalidraw");
    const { session, stopped } = refused(tab!, "client-id-in-use");
    const atStop = { dials: sceneSockets.length, claim: session.closeReading().appStateClaim, ...saveLine(tab!) };
    vi.spyOn(api, "readStream").mockResolvedValue({ path: tab!.path, content: SCENE_BUFFER, mtime: 2, mtime_ns: "2000000000",
      authority_version: 3, writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    // The tab's host lets go of the session while the tab loads, and takes one when the load is in.
    const reload = reloadTabFromDisk(tab!.id);
    releaseSceneSession(tab!.id, { immediate: true });
    await reload;
    acquireSceneSession(readTab(tab!.id)!);
    const sock = lastSceneSocket();
    sock.open();
    sock.hello();
    sock.frame(echoedSnapshot(sock));

    expect({ atStop, reload: { fresh: sock.query().get("client") !== stopped, resume: sock.query().get("resume"), state: readTab(tab!.id)?.doc?.state, ...saveLine(tab!) } })
      .toEqual({
        atStop: { dials: 1, claim: true, unsaved: true, line: true },
        reload: { fresh: true, resume: null, state: "attached", unsaved: false, line: false },
      });
  });
});

describe("a board whose server lost its binding", () => {
  test("a socket lost past the server's 61 s grace and its reaper: every dial carries the same id with resume=1, and the server's ordinary attach, echoed, is taken", () => {
    const [tab] = installBoards("boards/b.excalidraw");
    const { canvas, sock } = admitted(tab!);
    const id = sock.query().get("client");
    const lostAt = Date.now();
    sock.closeFromServer(1006);
    let dial = nextDial();
    while (Date.now() - lostAt < 61_000) {
      dial.closeFromServer(1006);
      dial = nextDial();
    }
    dial.open();
    dial.hello();
    dial.frame(echoedSnapshot(dial, [sceneElement("there")], { version: 5 }));
    const redials = sceneSockets.slice(1).map(optIn);

    expect({ redials: redials.every((d) => d.move === "1" && d.client === id && d.resume === "1"), many: redials.length > 3,
      handed: canvas.snapshots.at(-1)?.elements.map((el) => el.id), state: tab!.doc?.state, version: tab!.authorityVersion })
      .toEqual({ redials: true, many: true, handed: ["there"], state: "attached", version: 5 });
  });

  test("a server restart: the redial carries the same id with resume=1, and the restarted server's echoed snapshot is taken", () => {
    const [tab] = installBoards("boards/b.excalidraw");
    const { canvas, sock } = admitted(tab!);
    const id = sock.query().get("client");
    sock.closeFromServer(1012);
    const back = nextDial();
    back.open();
    back.hello();
    back.frame(echoedSnapshot(back, [sceneElement("fresh")], { mtime_ns: "9000000000" }));

    expect({ dial: optIn(back), handed: canvas.snapshots.at(-1)?.elements.map((el) => el.id), state: tab!.doc?.state, mtimeNs: tab!.savedMtimeNs })
      .toEqual({ dial: { move: "1", client: id, resume: "1" }, handed: ["fresh"], state: "attached", mtimeNs: "9000000000" });
  });
});
